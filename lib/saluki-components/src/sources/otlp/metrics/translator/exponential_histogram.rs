//! Translation of OTLP exponential histogram data points.

use ddsketch::DDSketch;
use otlp_protos::opentelemetry::proto::metrics::v1::ExponentialHistogramDataPoint as OtlpExponentialHistogramDataPoint;
use saluki_core::data_model::event::Event;
use tracing::{debug, warn};

use super::histogram::HistogramInfo;
use super::sketch::{convert_ddsketch_into_sketch, exponential_histogram_to_ddsketch};
use super::{infer_delta_interval, is_skippable, DataType, Dimensions, OtlpMetricsTranslator, TranslationContext};
use crate::sources::otlp::metrics::config::HistogramMode;

impl OtlpMetricsTranslator {
    pub(super) fn map_exponential_histogram_metrics(
        &mut self, base_dims: Dimensions, data_points: Vec<OtlpExponentialHistogramDataPoint>, delta: bool,
        context: &TranslationContext,
    ) -> Vec<Event> {
        let mut events = Vec::new();
        for dp in data_points.iter() {
            // One sketch holds every observation of the point, so the limit is on their total. Like the Agent, this
            // drops the whole point, with its aggregations. An `f64` sum does not overflow, and is exact at the limit.
            // https://github.com/DataDog/datadog-agent/blob/6ad3575/pkg/opentelemetry-mapping-go/otlp/metrics/validation.go#L35-L52
            let observations = [dp.positive.as_ref(), dp.negative.as_ref()]
                .into_iter()
                .flatten()
                .flat_map(|buckets| buckets.bucket_counts.iter())
                .fold(dp.zero_count as f64, |total, &count| total + count as f64);
            if observations > DDSketch::max_observation_count() as f64 {
                // The Agent warns once per metric name for this drop (`warnDroppedDataPoint` in
                // `otlp/metrics/validation.go`): the whole point disappears, with its aggregations, not only its
                // sketch. The names come from the sender, so the warning is rate-limited, and the counter below
                // counts every drop.
                if self.exphist_observation_limit_warns.allow() {
                    warn!(
                        metric_name = base_dims.name,
                        observations,
                        "Dropping exponential histogram points with more observations than a sketch can hold, with \
                         their aggregation metrics. This warning is rate-limited."
                    );
                }
                self.translator_metrics.dropped_histogram_conversion().increment(1);
                continue;
            }

            let start_ts = dp.start_time_unix_nano;
            let ts = dp.time_unix_nano;
            let shadowing_resource_attributes = self
                .config
                .resource_attributes_as_tags
                .then_some(context.resource_attributes);
            let point_dims = base_dims.with_attribute_map(&dp.attributes, shadowing_resource_attributes);

            let mut hist_info = HistogramInfo {
                ok: true,
                ..Default::default()
            };

            let count_dims = point_dims.with_suffix("count");

            let count_val = dp.count as f64;

            if delta {
                hist_info.count = dp.count;
            } else {
                let (delta, ok) = self.prev_pts.diff(&count_dims, start_ts, ts, count_val);

                if ok {
                    hist_info.count = delta as u64;
                } else {
                    hist_info.ok = false;
                }
            }

            let sum_dims = point_dims.with_suffix("sum");

            let sum = dp.sum.unwrap_or(0.0);

            if !is_skippable(sum) {
                if delta {
                    hist_info.sum = sum;
                } else {
                    let (delta, ok) = self
                        .prev_pts
                        .diff(&sum_dims, dp.start_time_unix_nano, dp.time_unix_nano, sum);

                    if ok {
                        hist_info.sum = delta;
                    } else {
                        hist_info.ok = false;
                    }
                }
            } else {
                hist_info.ok = false;
                self.translator_metrics.dropped_invalid_value().increment(1);
            }

            let min_dims = point_dims.with_suffix("min");
            let max_dims = point_dims.with_suffix("max");

            if self.config.send_histogram_aggregations && hist_info.ok {
                self.record_metric_event(
                    &count_dims,
                    hist_info.count as f64,
                    ts,
                    DataType::Count,
                    &mut events,
                    context,
                );

                self.record_metric_event(&sum_dims, hist_info.sum, ts, DataType::Count, &mut events, context);

                if delta {
                    if let Some(min) = dp.min {
                        self.record_metric_event(&min_dims, min, ts, DataType::Gauge, &mut events, context);
                    }

                    if let Some(max) = dp.max {
                        self.record_metric_event(&max_dims, max, ts, DataType::Gauge, &mut events, context);
                    }
                }
            }

            if self.config.hist_mode == HistogramMode::NoBuckets {
                continue;
            }

            let exp_hist_dd_sketch = match exponential_histogram_to_ddsketch(dp, delta) {
                Ok(sketch) => sketch,
                Err(e) => {
                    debug!(
                        metric_name = base_dims.name,
                        error = %e,
                        "Failed to convert ExponentialHistogram into DDSketch"
                    );
                    self.translator_metrics.dropped_histogram_conversion().increment(1);
                    continue;
                }
            };

            let mut agent_sketch = match convert_ddsketch_into_sketch(exp_hist_dd_sketch) {
                Ok(sketch) => sketch,
                Err(e) => {
                    debug!(
                        metric_name = base_dims.name,
                        error = %e,
                        "Failed to convert DDSketch into agent sketch"
                    );
                    self.translator_metrics.dropped_histogram_conversion().increment(1);
                    continue;
                }
            };

            // The bins hold observations that the exact count denies. No consumer can use such a sketch as a
            // distribution, and its bins can shift the percentiles of valid points that it merges with.
            //
            // This differs from (improves upon) the Agent:
            // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L320-L324
            if hist_info.ok && hist_info.count == 0 && !agent_sketch.is_empty() {
                debug!(
                    metric_name = base_dims.name,
                    "Dropping the distribution of an exponential histogram point with a count of zero and observations in its buckets."
                );
                self.translator_metrics.dropped_histogram_conversion().increment(1);
                continue;
            }

            if hist_info.ok {
                agent_sketch.set_count(hist_info.count);
                agent_sketch.set_sum(hist_info.sum);
                agent_sketch.set_avg(if hist_info.count > 0 {
                    hist_info.sum / hist_info.count as f64
                } else {
                    0.0
                });

                if hist_info.count == 1 {
                    agent_sketch.set_min(hist_info.sum);
                    agent_sketch.set_max(hist_info.sum);
                }
            }

            if delta {
                if let Some(min) = dp.min {
                    agent_sketch.set_min(min);
                }
                if let Some(max) = dp.max {
                    agent_sketch.set_max(max);
                }
            }

            let mut interval: i64 = 0;
            if self.config.infer_delta_interval && delta {
                interval = infer_delta_interval(start_ts, ts);
            }

            self.record_sketch_event(&point_dims, agent_sketch, ts, &mut events, context, interval);
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::metrics::v1::{
        exponential_histogram_data_point::Buckets as OtlpExponentialHistogramBuckets, metric::Data as OtlpMetricData,
        AggregationTemporality, ExponentialHistogram as OtlpExponentialHistogram, Metric as OtlpMetric,
    };
    use saluki_core::components::ComponentContext;
    use saluki_core::data_model::event::metric::MetricValues;
    use saluki_metrics::test::TestRecorder;

    use super::super::tests::{
        distribution_sketch, metric_by_name, nanos_from_seconds, resource_metrics_with_metric, scalar_value,
    };
    use super::*;
    use crate::sources::otlp::metrics::telemetry::OtlpMetricsTranslatorMetrics;
    use crate::sources::otlp::Metrics;

    #[test]
    fn exponential_histogram_nobuckets_emits_aggregations_without_distribution() {
        let metrics = Metrics::for_tests();
        let context = TranslationContext {
            resource_attributes: &[],
            metrics: &metrics,
        };
        let dims = Dimensions {
            name: "exponential.histogram".to_string(),
            ..Default::default()
        };
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.hist_mode = HistogramMode::NoBuckets;
        translator.config.send_histogram_aggregations = true;

        let point = OtlpExponentialHistogramDataPoint {
            count: 2,
            sum: Some(3.0),
            positive: Some(OtlpExponentialHistogramBuckets {
                bucket_counts: vec![2],
                ..Default::default()
            }),
            min: Some(1.0),
            max: Some(2.0),
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        };

        let events = translator.map_exponential_histogram_metrics(dims, vec![point], true, &context);

        let metric_names: Vec<_> = events
            .iter()
            .map(|event| {
                event
                    .try_as_metric()
                    .expect("event should be a metric")
                    .context()
                    .name()
            })
            .collect();
        assert_eq!(
            metric_names,
            vec![
                "exponential.histogram.count",
                "exponential.histogram.sum",
                "exponential.histogram.min",
                "exponential.histogram.max",
            ]
        );
        assert!(events.iter().all(|event| {
            !matches!(
                event.try_as_metric().expect("event should be a metric").values(),
                MetricValues::Distribution(_)
            )
        }));
    }

    fn run_exponential_histogram(
        translator: &mut OtlpMetricsTranslator, name: &str, data_points: Vec<OtlpExponentialHistogramDataPoint>,
        delta: bool, metrics: &Metrics,
    ) -> Vec<Event> {
        let dims = Dimensions {
            name: name.to_string(),
            ..Default::default()
        };
        let context = TranslationContext {
            resource_attributes: &[],
            metrics,
        };
        translator.map_exponential_histogram_metrics(dims, data_points, delta, &context)
    }

    fn exp_histogram_dp(count: u64, sum: f64, min: Option<f64>, max: Option<f64>) -> OtlpExponentialHistogramDataPoint {
        OtlpExponentialHistogramDataPoint {
            count,
            sum: Some(sum),
            min,
            max,
            scale: 0,
            zero_count: 0,
            positive: Some(OtlpExponentialHistogramBuckets {
                offset: 0,
                bucket_counts: vec![1, 1, 1],
            }),
            negative: None,
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        }
    }

    #[test]
    fn exponential_histogram_delta_emits_single_sketch() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let dp = exp_histogram_dp(3, 6.0, None, None);
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp], true, &metrics);

        assert_eq!(events.len(), 1, "delta exponential histogram emits a single sketch");
        let metric = events[0].try_as_metric().unwrap();
        assert_eq!(metric.context().name(), "otlp.exphist");
        assert_eq!(
            distribution_sketch(metric).count(),
            3,
            "sketch count should match the histogram count"
        );
    }

    #[test]
    fn exponential_histogram_delta_with_count_zero_and_populated_buckets_emits_no_distribution() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator.config.with_send_histogram_aggregations(true);

        let dp = OtlpExponentialHistogramDataPoint {
            positive: Some(OtlpExponentialHistogramBuckets {
                offset: 0,
                bucket_counts: vec![2],
            }),
            ..exp_histogram_dp(0, 3.0, None, None)
        };
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp], true, &metrics);

        assert_eq!(events.len(), 2, "expected the count and the sum, and no distribution");
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.exphist.count")), 0.0);
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.exphist.sum")), 3.0);
    }

    #[test]
    fn exponential_histogram_delta_with_a_valid_sibling_drops_only_the_point_that_has_count_zero() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let contradictory = exp_histogram_dp(0, 3.0, None, None);
        let valid = OtlpExponentialHistogramDataPoint {
            time_unix_nano: nanos_from_seconds(2),
            ..exp_histogram_dp(3, 6.0, None, None)
        };
        let events = run_exponential_histogram(
            &mut translator,
            "otlp.exphist",
            vec![contradictory, valid],
            true,
            &metrics,
        );

        assert_eq!(events.len(), 1);
        assert_eq!(distribution_sketch(events[0].try_as_metric().unwrap()).count(), 3);
    }

    #[test]
    fn exponential_histogram_delta_with_count_zero_and_no_buckets_emits_no_populated_sketch() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let dp = OtlpExponentialHistogramDataPoint {
            positive: None,
            ..exp_histogram_dp(0, 0.0, None, None)
        };
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp], true, &metrics);

        assert_eq!(events.len(), 1, "a valid empty point keeps its empty sketch");
        let sketch = distribution_sketch(events[0].try_as_metric().unwrap());
        assert!(sketch.bins().is_empty());
    }

    #[test]
    fn exponential_histogram_aggregations_emit_count_sum_min_max_and_sketch() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator.config.with_send_histogram_aggregations(true);

        let dp = exp_histogram_dp(3, 6.0, Some(0.5), Some(4.0));
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp], true, &metrics);

        // count, sum, min, max, then the sketch.
        assert_eq!(events.len(), 5);
        let count = events[0].try_as_metric().unwrap();
        assert_eq!(count.context().name(), "otlp.exphist.count");
        assert_eq!(count.values(), &MetricValues::counter((1, 3.0)));

        let sum = events[1].try_as_metric().unwrap();
        assert_eq!(sum.context().name(), "otlp.exphist.sum");
        assert_eq!(sum.values(), &MetricValues::counter((1, 6.0)));

        let min = events[2].try_as_metric().unwrap();
        assert_eq!(min.context().name(), "otlp.exphist.min");
        assert_eq!(min.values(), &MetricValues::gauge((1, 0.5)));

        let max = events[3].try_as_metric().unwrap();
        assert_eq!(max.context().name(), "otlp.exphist.max");
        assert_eq!(max.values(), &MetricValues::gauge((1, 4.0)));

        let sketch = events[4].try_as_metric().unwrap();
        assert_eq!(sketch.context().name(), "otlp.exphist");
        assert_eq!(distribution_sketch(sketch).count(), 3);
    }

    #[test]
    fn exponential_histogram_cumulative_is_dropped() {
        // Only delta temporality is supported; cumulative exponential histograms are dropped.
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let dp = exp_histogram_dp(3, 6.0, None, None);
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp], false, &metrics);

        assert!(events.is_empty());
    }

    #[test]
    fn exponential_histogram_cumulative_temporality_is_dropped_via_translate_metrics() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let metric = OtlpMetric {
            name: "otlp.exphist.cumulative".to_string(),
            data: Some(OtlpMetricData::ExponentialHistogram(OtlpExponentialHistogram {
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                data_points: vec![exp_histogram_dp(3, 6.0, None, None)],
            })),
            ..Default::default()
        };

        let (events_iter, _) = translator
            .translate_metrics(resource_metrics_with_metric(metric), &metrics)
            .expect("translation should succeed");
        let events = events_iter.collect::<Vec<_>>();

        assert!(
            events.is_empty(),
            "cumulative exponential histogram must be dropped with no events emitted"
        );
    }

    // Like the Agent's, the translator does not check the minimum of an exponential histogram point for a non-finite
    // value before it emits the minimum as the gauge `.min`. The encoder drops the non-finite gauge, so it does not
    // reach the wire. This test pins the parity with the Agent. A fix in the translator changes these assertions.
    // https://github.com/DataDog/datadog-agent/blob/92824ec3d3/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L285-L298
    #[test]
    fn delta_exponential_histogram_emits_a_nan_minimum_next_to_finite_count_sum_and_maximum() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator
            .config
            .with_histogram_mode(HistogramMode::NoBuckets)
            .with_send_histogram_aggregations(true);

        let dp = exp_histogram_dp(2, 4.0, Some(f64::NAN), Some(3.0));
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp], true, &metrics);

        assert_eq!(events.len(), 4, "expected count, sum, min and max");
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.exphist.count")), 2.0);
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.exphist.sum")), 4.0);
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.exphist.max")), 3.0);
        assert!(scalar_value(metric_by_name(&events, "otlp.exphist.min")).is_nan());
    }

    fn dropped_histogram_conversions(recorder: &TestRecorder) -> Option<u64> {
        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("reason", "histogram_conversion"),
        ];
        recorder.counter(("component_events_dropped_total", tags))
    }

    #[test]
    fn point_over_observation_limit_is_dropped_with_its_aggregations() {
        let recorder = TestRecorder::default();
        let _recorder_guard = ::metrics::set_default_local_recorder(&recorder);
        let translator_metrics =
            OtlpMetricsTranslatorMetrics::from_component_context(&ComponentContext::test_source("otlp_test"));
        let metrics = Metrics::for_tests();

        for hist_mode in [HistogramMode::Distributions, HistogramMode::NoBuckets] {
            let mut translator = OtlpMetricsTranslator::for_tests_with_translator_metrics(translator_metrics.clone());
            translator.config = translator
                .config
                .with_histogram_mode(hist_mode)
                .with_send_histogram_aggregations(true);

            // One bin of the agent sketch holds at most 65535 observations, so this point needs about 7e13 bins.
            let dp = OtlpExponentialHistogramDataPoint {
                zero_count: 1 << 62,
                positive: None,
                ..exp_histogram_dp(1 << 62, 0.0, None, None)
            };
            let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp], true, &metrics);

            assert!(events.is_empty(), "{:?}: {:?}", hist_mode, events);
        }
        assert_eq!(dropped_histogram_conversions(&recorder), Some(2));
    }

    #[test]
    fn point_at_observation_limit_keeps_its_sketch() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        let limit = DDSketch::max_observation_count();

        let dp = OtlpExponentialHistogramDataPoint {
            zero_count: limit - 3,
            positive: Some(OtlpExponentialHistogramBuckets {
                offset: 0,
                bucket_counts: vec![1, 1],
            }),
            negative: Some(OtlpExponentialHistogramBuckets {
                offset: 0,
                bucket_counts: vec![1],
            }),
            ..exp_histogram_dp(limit, 0.0, None, None)
        };
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp.clone()], true, &metrics);

        assert_eq!(events.len(), 1);
        assert_eq!(distribution_sketch(events[0].try_as_metric().unwrap()).count(), limit);

        let one_past_limit = OtlpExponentialHistogramDataPoint {
            zero_count: limit - 2,
            ..dp
        };
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![one_past_limit], true, &metrics);

        assert!(events.is_empty());
    }

    #[test]
    fn point_with_an_unconvertible_bucket_keeps_its_aggregations() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator.config.with_send_histogram_aggregations(true);

        // The second bucket has the index i32::MAX + 1.
        let dp = OtlpExponentialHistogramDataPoint {
            positive: Some(OtlpExponentialHistogramBuckets {
                offset: i32::MAX,
                bucket_counts: vec![1, 1],
            }),
            ..exp_histogram_dp(2, 4.0, None, None)
        };
        let events = run_exponential_histogram(&mut translator, "otlp.exphist", vec![dp], true, &metrics);

        assert_eq!(events.len(), 2, "expected the count and the sum, and no distribution");
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.exphist.count")), 2.0);
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.exphist.sum")), 4.0);
    }
}
