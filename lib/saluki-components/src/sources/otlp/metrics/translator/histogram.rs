//! Translation of OTLP explicit-bucket histogram data points.

use std::time::Instant;

use ddsketch::{Bucket, DDSketch};
use otlp_protos::opentelemetry::proto::metrics::v1::{DataPointFlags, HistogramDataPoint as OtlpHistogramDataPoint};
use saluki_core::data_model::event::Event;
use saluki_error::{generic_error, GenericError};
use tracing::{debug, warn};

use super::go_float::{go_max, go_min, GoFloat};
use super::{infer_delta_interval, is_skippable, DataType, Dimensions, OtlpMetricsTranslator, TranslationContext};
use crate::sources::otlp::metrics::config::HistogramMode;

#[derive(Debug, Default)]
pub(super) struct HistogramInfo {
    pub(super) sum: f64,
    pub(super) count: u64,
    pub(super) has_min_from_last_time_window: bool,
    pub(super) has_max_from_last_time_window: bool,
    pub(super) ok: bool,
}

fn get_bounds(explicit_bounds: &[f64], idx: usize) -> (f64, f64) {
    let lower = if idx > 0 {
        explicit_bounds[idx - 1]
    } else {
        f64::NEG_INFINITY
    };
    let upper = if idx < explicit_bounds.len() {
        explicit_bounds[idx]
    } else {
        f64::INFINITY
    };
    (lower, upper)
}

/// Checks that a histogram point has one more bucket count than explicit bounds, or no bucket counts.
///
/// A point without bucket counts has no buckets, whatever its bounds. The Agent applies the same check when it reads
/// the buckets as a sketch or as counters, and not before:
/// https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L364-L367
/// https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L533-L536
fn check_bucket_lengths(point_dims: &Dimensions, p: &OtlpHistogramDataPoint) -> Result<(), GenericError> {
    let bucket_count = p.bucket_counts.len();
    let bound_count = p.explicit_bounds.len();
    if bucket_count > 0 && bucket_count != bound_count + 1 {
        return Err(generic_error!(
            "Histogram '{}' has {} bucket counts but {} explicit bounds; bucket count must equal bound count plus one.",
            point_dims.name,
            bucket_count,
            bound_count
        ));
    }
    Ok(())
}

impl OtlpMetricsTranslator {
    fn get_sketch_buckets(
        &mut self, context: &TranslationContext, point_dims: Dimensions, p: &OtlpHistogramDataPoint, delta: bool,
        events: &mut Vec<Event>, hist_info: HistogramInfo, now: Instant,
    ) -> Result<(), GenericError> {
        check_bucket_lengths(&point_dims, p)?;

        let start_ts = p.start_time_unix_nano;
        let ts = p.time_unix_nano;

        let mut qa = DDSketch::default();
        let mut bucket_counts = p.bucket_counts.clone();
        let mut explicit_bounds = p.explicit_bounds.clone();

        if bucket_counts.is_empty() && hist_info.ok {
            explicit_bounds.clear();

            if hist_info.has_min_from_last_time_window {
                bucket_counts.push(0);
                explicit_bounds.push(p.min.unwrap_or(0.0));
            }

            bucket_counts.push(hist_info.count);

            if hist_info.has_max_from_last_time_window {
                bucket_counts.push(0);
                explicit_bounds.push(p.max.unwrap_or(0.0));
            }
        }

        let (mut min_bound, mut max_bound) = (0.0, 0.0);
        let mut min_bound_set: bool = false;
        let mut buckets: Vec<Bucket> = Vec::new();
        for (j, &count) in bucket_counts.iter().enumerate() {
            let (lower_bound, upper_bound) = get_bounds(&explicit_bounds, j);
            let (original_lower_bound, original_upper_bound) = (lower_bound, upper_bound);

            let bucket_dims = point_dims.add_tags([
                format!("lower_bound:{}", GoFloat(lower_bound)),
                format!("upper_bound:{}", GoFloat(upper_bound)),
            ]);

            let (dx, ok) = self.prev_pts.diff(&bucket_dims, start_ts, ts, count as f64, now);

            let non_zero_bucket: bool;
            if delta {
                non_zero_bucket = count > 0u64;
                buckets.push(Bucket {
                    upper_limit: upper_bound,
                    count,
                });
            } else {
                non_zero_bucket = ok && dx > 0f64;
                if ok {
                    buckets.push(Bucket {
                        upper_limit: upper_bound,
                        count: dx as u64,
                    });
                }
            }

            if non_zero_bucket {
                if !min_bound_set {
                    min_bound = original_lower_bound;
                    min_bound_set = true;
                }
                max_bound = original_upper_bound
            }
        }
        qa.insert_interpolate_buckets(buckets)
            .map_err(|e| generic_error!("Failed to insert interpolated buckets: {}", e))?;

        if qa.is_empty() {
            return Ok(());
        }

        if hist_info.ok {
            // The bins hold observations that the exact count denies. No consumer can use such a sketch as a
            // distribution, and its bins can shift the percentiles of valid points that it merges with.
            //
            // This differs from (improves upon) the Agent:
            // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L469-L474
            if hist_info.count == 0 {
                debug!(
                    metric_name = point_dims.name,
                    "Dropping the distribution of a histogram point with a count of zero and observations in its buckets."
                );
                self.translator_metrics.dropped_histogram_conversion().increment(1);
                return Ok(());
            }

            qa.set_count(hist_info.count);
            qa.set_sum(hist_info.sum);
            qa.set_avg(hist_info.sum / hist_info.count as f64);
        }

        if min_bound_set {
            if !min_bound.is_infinite() {
                qa.set_min(min_bound);
            }
            if !max_bound.is_infinite() {
                qa.set_max(max_bound);
            }
        }

        if hist_info.has_min_from_last_time_window {
            qa.set_min(p.min.unwrap_or(0.0));
        } else if let Some(min) = p.min {
            qa.set_min(go_max(min, qa.min().unwrap()));
        }

        if hist_info.has_max_from_last_time_window {
            qa.set_max(p.max.unwrap_or(0.0));
        } else if let Some(max) = p.max {
            qa.set_max(go_min(max, qa.max().unwrap()));
        }

        // The point's extrema can contradict each other or its buckets. Like the Agent, keep the point's minimum when
        // the sketch uses it, and the maximum otherwise. A NaN fails the comparison and stays:
        // https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L503-L510
        let (min, max) = (qa.min().unwrap(), qa.max().unwrap());
        if min > max {
            if p.min == Some(min) {
                qa.set_max(min);
            } else {
                qa.set_min(max);
            }
        }

        let mut interval: i64 = 0;
        if self.config.infer_delta_interval && delta {
            interval = infer_delta_interval(start_ts, ts);
        }

        self.record_sketch_event(&point_dims, qa, ts, events, context, interval);

        Ok(())
    }

    fn get_legacy_buckets(
        &mut self, context: &TranslationContext, point_dims: Dimensions, p: OtlpHistogramDataPoint, delta: bool,
        events: &mut Vec<Event>, now: Instant,
    ) -> Result<(), GenericError> {
        check_bucket_lengths(&point_dims, &p)?;

        let start_ts = p.start_time_unix_nano;
        let ts = p.time_unix_nano;

        let base_bucket_dims = &point_dims.with_suffix("bucket");
        for idx in 0..p.bucket_counts.len() {
            let (lower_bound, upper_bound) = get_bounds(&p.explicit_bounds, idx);

            let bucket_dims = base_bucket_dims.add_tags([
                format!("lower_bound:{}", GoFloat(lower_bound)),
                format!("upper_bound:{}", GoFloat(upper_bound)),
            ]);
            let count = p.bucket_counts[idx];
            let (dx, ok) = self.prev_pts.diff(&bucket_dims, start_ts, ts, count as f64, now);
            if delta {
                self.record_metric_event(&bucket_dims, count as f64, ts, DataType::Count, events, context);
            } else if ok {
                self.record_metric_event(&bucket_dims, dx, ts, DataType::Count, events, context);
            }
        }
        Ok(())
    }

    pub(super) fn map_histogram_metrics(
        &mut self, base_dims: Dimensions, data_points: Vec<OtlpHistogramDataPoint>, delta: bool,
        context: &TranslationContext,
    ) -> Vec<Event> {
        let mut events = Vec::new();

        for dp in data_points {
            if dp.flags & (DataPointFlags::NoRecordedValueMask as u32) != 0 {
                continue;
            }

            let shadowing_resource_attributes = self
                .config
                .resource_attributes_as_tags
                .then_some(context.resource_attributes);
            let point_dims = base_dims.with_attribute_map(&dp.attributes, shadowing_resource_attributes);
            let now = Instant::now();

            let mut hist_info = HistogramInfo {
                ok: true,
                ..Default::default()
            };

            let count_dims = point_dims.with_suffix("count");
            let sum_dims = point_dims.with_suffix("sum");
            let min_dims = point_dims.with_suffix("min");
            let max_dims = point_dims.with_suffix("max");

            // Handle the histogram's total count.
            let count_val = dp.count as f64;

            if delta {
                hist_info.count = dp.count;
            } else {
                let (delta, ok) =
                    self.prev_pts
                        .diff(&count_dims, dp.start_time_unix_nano, dp.time_unix_nano, count_val, now);

                // A count that goes down is a reset and leaves no delta to report. The `as u64` cast would turn
                // the negative delta into a zero, which the zero-count guard in `get_sketch_buckets` would take
                // for a real count of zero. The Agent applies the same rule:
                // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L103-L107
                if ok && delta >= 0.0 {
                    hist_info.count = delta as u64;
                } else {
                    hist_info.ok = false;
                }
            }

            // Handle the histogram's total sum.
            let sum = dp.sum.unwrap_or(0.0);

            if !is_skippable(sum) {
                if delta {
                    hist_info.sum = sum;
                } else {
                    let (delta, ok) =
                        self.prev_pts
                            .diff(&sum_dims, dp.start_time_unix_nano, dp.time_unix_nano, sum, now);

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

            if let Some(min) = dp.min {
                hist_info.has_min_from_last_time_window = delta
                    || self
                        .prev_pts
                        .put_and_check_min(&min_dims, dp.start_time_unix_nano, dp.time_unix_nano, min, now);
            }

            if let Some(max) = dp.max {
                hist_info.has_max_from_last_time_window = delta
                    || self
                        .prev_pts
                        .put_and_check_max(&max_dims, dp.start_time_unix_nano, dp.time_unix_nano, max, now);
            }

            // Only proceed if both sum and count were processed correctly.
            if self.config.send_histogram_aggregations && hist_info.ok {
                let ts = dp.time_unix_nano;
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

            match self.config.hist_mode {
                HistogramMode::NoBuckets => {
                    continue;
                }
                HistogramMode::Counters => {
                    if let Err(e) = self.get_legacy_buckets(context, point_dims, dp, delta, &mut events, now) {
                        warn!(error = %e, "Failed to convert histogram buckets to counters, dropping the buckets of the data point.");
                        self.translator_metrics.dropped_histogram_conversion().increment(1);
                    }
                }
                HistogramMode::Distributions => {
                    if let Err(e) =
                        self.get_sketch_buckets(context, point_dims, &dp, delta, &mut events, hist_info, now)
                    {
                        warn!(error = %e, "Failed to convert histogram buckets to sketch, dropping the sketch of the data point.");
                        self.translator_metrics.dropped_histogram_conversion().increment(1);
                    }
                }
            }
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::metrics::v1::{
        number_data_point::Value as OtlpNumberDataPointValue, NumberDataPoint as OtlpNumberDataPoint,
    };
    use saluki_core::data_model::{event::metric::MetricValues, tags::BorrowedTag};
    use saluki_metrics::test::TestRecorder;

    use super::super::tests::{
        distribution_sketch, dropped_points, metric_by_name, nanos_from_seconds, scalar_value, test_translator_metrics,
    };
    use super::*;
    use crate::sources::otlp::Metrics;

    /// Maps one delta point of the histogram `malformed.histogram` in `mode`, with the aggregations.
    ///
    /// Returns the events and the number of `histogram_conversion` drops.
    fn map_delta_point(mode: HistogramMode, points: Vec<OtlpHistogramDataPoint>) -> (Vec<Event>, u64) {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = Metrics::for_tests();
        let mut translator = translator_with_aggregations(&recorder);
        translator.config.hist_mode = mode;
        let events = run_histogram(&mut translator, "malformed.histogram", points, true, &metrics);
        (events, dropped_points(&recorder, "histogram_conversion"))
    }

    /// The names of the events, with `(sketch)` after the name of a distribution.
    fn event_names(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                let metric = event.try_as_metric().expect("event should be a metric");
                match metric.values() {
                    MetricValues::Distribution(_) => format!("{} (sketch)", metric.context().name()),
                    _ => metric.context().name().to_string(),
                }
            })
            .collect()
    }

    const AGGREGATIONS: [&str; 4] = [
        "malformed.histogram.count",
        "malformed.histogram.sum",
        "malformed.histogram.min",
        "malformed.histogram.max",
    ];

    // The Agent emits the aggregations of a point before it reads the buckets, and checks the length of the buckets only
    // in the modes that read them:
    // https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L133-L162
    //
    // On a length mismatch, the Agent fails the export of the whole batch. ADP drops only the buckets or the sketch of
    // the point, and counts the drop. A bucket array that is too long once made ADP index past the bounds.
    #[test]
    fn mismatched_bucket_and_bound_lengths_keep_the_aggregations_and_drop_only_the_buckets() {
        let shapes = [(vec![1, 2], vec![1.0, 10.0]), (vec![1, 2, 3, 4], vec![1.0])];
        let modes = [
            (HistogramMode::NoBuckets, 0),
            (HistogramMode::Counters, 1),
            (HistogramMode::Distributions, 1),
        ];
        for (bucket_counts, explicit_bounds) in shapes {
            for (mode, drops) in modes {
                let point = OtlpHistogramDataPoint {
                    count: 3,
                    sum: Some(12.0),
                    min: Some(0.5),
                    max: Some(20.0),
                    bucket_counts: bucket_counts.clone(),
                    explicit_bounds: explicit_bounds.clone(),
                    time_unix_nano: nanos_from_seconds(1),
                    ..Default::default()
                };
                let (events, dropped) = map_delta_point(mode, vec![point]);

                let context = format!("{mode:?} with {bucket_counts:?} and {explicit_bounds:?}");
                assert_eq!(event_names(&events), AGGREGATIONS, "{context}");
                assert_eq!(scalar_value(metric_by_name(&events, AGGREGATIONS[0])), 3.0, "{context}");
                assert_eq!(
                    scalar_value(metric_by_name(&events, AGGREGATIONS[1])),
                    12.0,
                    "{context}"
                );
                assert_eq!(dropped, drops, "{context}");
            }
        }
    }

    // A point without bucket counts is bucketless in every mode, whatever its bounds. The Agent builds the sketch of
    // such a point from its count, and ignores its bounds:
    // https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L371-L389
    #[test]
    fn empty_bucket_counts_with_bounds_are_bucketless_in_every_mode() {
        for mode in [
            HistogramMode::NoBuckets,
            HistogramMode::Counters,
            HistogramMode::Distributions,
        ] {
            let point = OtlpHistogramDataPoint {
                count: 4,
                sum: Some(9.0),
                min: Some(1.0),
                max: Some(8.0),
                bucket_counts: vec![],
                explicit_bounds: vec![1.0, 10.0],
                time_unix_nano: nanos_from_seconds(1),
                ..Default::default()
            };
            let (events, dropped) = map_delta_point(mode, vec![point]);

            let mut expected = AGGREGATIONS.map(String::from).to_vec();
            if mode == HistogramMode::Distributions {
                expected.push("malformed.histogram (sketch)".to_string());
                let sketch = distribution_sketch(events.last().unwrap().try_as_metric().unwrap());
                assert_eq!(sketch.count(), 4);
                assert_eq!(sketch.sum(), Some(9.0));
                assert_eq!((sketch.min(), sketch.max()), (Some(1.0), Some(8.0)));
            }
            assert_eq!(event_names(&events), expected, "{mode:?}");
            assert_eq!(dropped, 0, "{mode:?}");
        }
    }

    #[test]
    fn a_malformed_point_does_not_drop_the_sketch_of_a_valid_sibling() {
        let malformed = OtlpHistogramDataPoint {
            count: 3,
            sum: Some(12.0),
            bucket_counts: vec![1, 2],
            explicit_bounds: vec![1.0, 10.0],
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        };
        let valid = OtlpHistogramDataPoint {
            count: 7,
            sum: Some(30.0),
            bucket_counts: vec![1, 2, 4],
            explicit_bounds: vec![1.0, 10.0],
            time_unix_nano: nanos_from_seconds(2),
            ..Default::default()
        };
        let (events, dropped) = map_delta_point(HistogramMode::Distributions, vec![malformed, valid]);

        assert_eq!(
            event_names(&events),
            [
                "malformed.histogram.count",
                "malformed.histogram.sum",
                "malformed.histogram.count",
                "malformed.histogram.sum",
                "malformed.histogram (sketch)",
            ]
        );
        let sketch = distribution_sketch(events.last().unwrap().try_as_metric().unwrap());
        assert_eq!(sketch.count(), 7);
        assert_eq!(sketch.sum(), Some(30.0));
        assert_eq!(dropped, 1);
    }

    // The length check runs when the translator reads the buckets, after the aggregations. A malformed point updates
    // the caches of the count and the sum, and leaves the caches of the buckets alone.
    #[test]
    fn malformed_cumulative_histogram_updates_aggregation_caches_and_not_bucket_caches() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config.hist_mode = HistogramMode::Counters;
        translator.config.send_histogram_aggregations = true;

        let malformed = OtlpHistogramDataPoint {
            count: 5,
            sum: Some(8.0),
            bucket_counts: vec![1],
            explicit_bounds: vec![1.0, 2.0],
            start_time_unix_nano: nanos_from_seconds(1),
            time_unix_nano: nanos_from_seconds(2),
            ..Default::default()
        };
        let valid = OtlpHistogramDataPoint {
            count: 12,
            sum: Some(20.0),
            bucket_counts: vec![5, 7],
            explicit_bounds: vec![1.0],
            start_time_unix_nano: nanos_from_seconds(1),
            time_unix_nano: nanos_from_seconds(3),
            ..Default::default()
        };

        let events = run_histogram(
            &mut translator,
            "malformed.histogram",
            vec![malformed, valid],
            false,
            &metrics,
        );

        // The buckets of the valid point are the first that the translator sees, so they have no difference.
        assert_eq!(event_names(&events), AGGREGATIONS[..2]);
        assert_eq!(scalar_value(metric_by_name(&events, AGGREGATIONS[0])), 7.0);
        assert_eq!(scalar_value(metric_by_name(&events, AGGREGATIONS[1])), 12.0);
    }

    // When the minimum of the sketch is larger than its maximum, the Agent keeps the point's minimum if the sketch uses
    // it, and the maximum otherwise:
    // https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L503-L510
    #[test]
    fn a_sketch_minimum_above_its_maximum_collapses_like_the_agent() {
        let (inf, neg_inf) = (f64::INFINITY, f64::NEG_INFINITY);
        let cases = [
            // (min, max, sketch min and max)
            (Some(5.0), Some(2.0), 5.0),
            // The buckets give the minimum 1, above the point's maximum.
            (None, Some(0.5), 0.5),
            (Some(inf), Some(neg_inf), inf),
        ];
        for (min, max, expected) in cases {
            let point = OtlpHistogramDataPoint {
                count: 2,
                sum: Some(7.0),
                min,
                max,
                bucket_counts: vec![0, 2, 0],
                explicit_bounds: vec![1.0, 10.0],
                time_unix_nano: nanos_from_seconds(1),
                ..Default::default()
            };
            let (events, _) = map_delta_point(HistogramMode::Distributions, vec![point]);

            let sketch = distribution_sketch(metric_by_name(&events, "malformed.histogram"));
            assert_eq!(
                (sketch.min(), sketch.max()),
                (Some(expected), Some(expected)),
                "{min:?} and {max:?}"
            );
        }
    }

    #[track_caller]
    fn assert_bucket_events(events: &[Event], values: &[f64], timestamp: u64) {
        let bounds = [("-inf", "1.0"), ("1.0", "inf")];
        assert_eq!(events.len(), values.len());
        for ((event, value), (lower, upper)) in events.iter().zip(values).zip(bounds) {
            let metric = event.try_as_metric().expect("event should be a metric");
            assert_eq!(metric.context().name(), "valid.histogram.bucket");
            assert_eq!(metric.values(), &MetricValues::counter((timestamp, *value)));
            let tags = metric.context().tags();
            let lower_bound = tags.get_single_tag("lower_bound").unwrap();
            let upper_bound = tags.get_single_tag("upper_bound").unwrap();
            assert_eq!(BorrowedTag::from(lower_bound).value(), Some(lower));
            assert_eq!(BorrowedTag::from(upper_bound).value(), Some(upper));
        }
    }

    #[test]
    fn valid_bucket_counters_preserve_bounds_and_cumulative_diffs() {
        let metrics = Metrics::for_tests();
        let context = TranslationContext {
            resource_attributes: &[],
            metrics: &metrics,
        };
        let dims = Dimensions {
            name: "valid.histogram".to_string(),
            ..Default::default()
        };

        let mut delta_translator = OtlpMetricsTranslator::for_tests();
        delta_translator.config.hist_mode = HistogramMode::Counters;
        let delta_point = OtlpHistogramDataPoint {
            count: 5,
            sum: Some(8.0),
            bucket_counts: vec![2, 3],
            explicit_bounds: vec![1.0],
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        };
        let delta_events = delta_translator.map_histogram_metrics(dims.clone(), vec![delta_point], true, &context);
        assert_bucket_events(&delta_events, &[2.0, 3.0], 1);

        let mut cumulative_translator = OtlpMetricsTranslator::for_tests();
        cumulative_translator.config.hist_mode = HistogramMode::Counters;
        let initial_point = OtlpHistogramDataPoint {
            count: 5,
            sum: Some(8.0),
            bucket_counts: vec![2, 3],
            explicit_bounds: vec![1.0],
            start_time_unix_nano: nanos_from_seconds(1),
            time_unix_nano: nanos_from_seconds(2),
            ..Default::default()
        };
        let next_point = OtlpHistogramDataPoint {
            count: 12,
            sum: Some(20.0),
            bucket_counts: vec![5, 7],
            explicit_bounds: vec![1.0],
            start_time_unix_nano: nanos_from_seconds(1),
            time_unix_nano: nanos_from_seconds(3),
            ..Default::default()
        };
        let initial_events =
            cumulative_translator.map_histogram_metrics(dims.clone(), vec![initial_point], false, &context);
        assert!(initial_events.is_empty());
        let cumulative_events = cumulative_translator.map_histogram_metrics(dims, vec![next_point], false, &context);
        assert_bucket_events(&cumulative_events, &[3.0, 4.0], 3);
    }

    #[test]
    fn cumulative_histogram_emits_no_distribution_when_exact_count_is_zero_and_buckets_are_populated() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = Metrics::for_tests();
        let mut translator =
            OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(&recorder));
        let dims = Dimensions {
            name: "metric.example".to_string(),
            ..Default::default()
        };
        let context = TranslationContext {
            resource_attributes: &[],
            metrics: &metrics,
        };
        let start_ts = translator.process_start_time_ns + 1;
        let mut events = Vec::new();

        let seed = OtlpHistogramDataPoint {
            start_time_unix_nano: start_ts,
            time_unix_nano: start_ts + nanos_from_seconds(1),
            count: 0,
            sum: Some(0.0),
            bucket_counts: vec![0, 0],
            explicit_bounds: vec![100.0],
            min: Some(0.0),
            max: Some(100.0),
            ..Default::default()
        };
        translator
            .get_sketch_buckets(
                &context,
                dims.clone(),
                &seed,
                false,
                &mut events,
                HistogramInfo::default(),
                Instant::now(),
            )
            .expect("seeding cumulative bucket state should succeed");
        assert!(events.is_empty());

        let point = OtlpHistogramDataPoint {
            start_time_unix_nano: start_ts,
            time_unix_nano: start_ts + nanos_from_seconds(2),
            count: 0,
            sum: Some(0.0),
            bucket_counts: vec![0, 10],
            explicit_bounds: vec![100.0],
            min: Some(0.0),
            max: Some(100.0),
            ..Default::default()
        };
        translator
            .get_sketch_buckets(
                &context,
                dims.clone(),
                &point,
                false,
                &mut events,
                HistogramInfo {
                    ok: true,
                    count: 0,
                    sum: 0.0,
                    ..Default::default()
                },
                Instant::now(),
            )
            .expect("translating cumulative bucket deltas should succeed");

        assert!(
            events.is_empty(),
            "the point has no observations by count and some by bucket"
        );
        assert_eq!(
            dropped_points(&recorder, "histogram_conversion"),
            1,
            "the zero-count guard dropped the distribution"
        );

        // The count of the next point matches its bucket deltas of 3 and 2, so the deltas must build bins.
        let next = OtlpHistogramDataPoint {
            start_time_unix_nano: start_ts,
            time_unix_nano: start_ts + nanos_from_seconds(3),
            count: 5,
            sum: Some(30.0),
            bucket_counts: vec![3, 12],
            explicit_bounds: vec![100.0],
            ..Default::default()
        };
        translator
            .get_sketch_buckets(
                &context,
                dims,
                &next,
                false,
                &mut events,
                HistogramInfo {
                    ok: true,
                    count: 5,
                    sum: 30.0,
                    ..Default::default()
                },
                Instant::now(),
            )
            .expect("translating cumulative bucket deltas should succeed");

        assert_eq!(events.len(), 1);
        let sketch = distribution_sketch(events[0].try_as_metric().expect("event should be a metric"));
        assert_eq!(sketch.count(), 5);
        assert_eq!(bin_total(sketch), 5);
        assert_eq!(dropped_points(&recorder, "histogram_conversion"), 1);
    }

    fn run_histogram(
        translator: &mut OtlpMetricsTranslator, name: &str, data_points: Vec<OtlpHistogramDataPoint>, delta: bool,
        metrics: &Metrics,
    ) -> Vec<Event> {
        let dims = Dimensions {
            name: name.to_string(),
            ..Default::default()
        };
        let context = TranslationContext {
            resource_attributes: &[],
            metrics,
        };
        translator.map_histogram_metrics(dims, data_points, delta, &context)
    }

    /// The names of the distributions in `events`.
    fn distribution_names(events: &[Event]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| event.try_as_metric())
            .filter(|metric| matches!(metric.values(), MetricValues::Distribution(_)))
            .map(|metric| metric.context().name())
            .collect()
    }

    /// The total of the counts of the bins of `sketch`.
    fn bin_total(sketch: &DDSketch) -> u32 {
        sketch.bins().iter().map(|bin| bin.count()).sum()
    }

    fn three_bucket_point(
        buckets: [u64; 3], count: u64, sum: f64, start_seconds: u64, seconds: u64,
    ) -> OtlpHistogramDataPoint {
        OtlpHistogramDataPoint {
            start_time_unix_nano: nanos_from_seconds(start_seconds),
            time_unix_nano: nanos_from_seconds(seconds),
            count,
            sum: Some(sum),
            bucket_counts: buckets.to_vec(),
            explicit_bounds: vec![10.0, 100.0],
            ..Default::default()
        }
    }

    fn translator_with_aggregations(recorder: &TestRecorder) -> OtlpMetricsTranslator {
        let mut translator =
            OtlpMetricsTranslator::for_tests_with_translator_metrics(test_translator_metrics(recorder));
        translator.config = translator.config.with_send_histogram_aggregations(true);
        translator
    }

    #[test]
    fn cumulative_histogram_emits_no_distribution_when_a_bucket_moves_and_the_count_does_not() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = Metrics::for_tests();
        let mut translator = translator_with_aggregations(&recorder);

        // Both points obey the count rule. A bucket goes down under one start time, so the count delta is 0 and the
        // bucket deltas are -1, 0 and 1.
        let points = vec![
            three_bucket_point([5, 5, 0], 10, 100.0, 1, 2),
            three_bucket_point([4, 5, 1], 10, 100.0, 1, 3),
        ];
        let events = run_histogram(&mut translator, "otlp.histogram", points, false, &metrics);

        assert!(distribution_names(&events).is_empty());
        assert_eq!(events.len(), 2, "expected the count and the sum of the second point");
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.histogram.count")), 0.0);
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.histogram.sum")), 0.0);
        assert_eq!(
            dropped_points(&recorder, "histogram_conversion"),
            1,
            "the zero-count guard dropped the distribution"
        );

        // The next point has the count deltas of its buckets, 0, 1 and 2, so the deltas must build bins.
        let next = three_bucket_point([4, 6, 3], 13, 130.0, 1, 4);
        let events = run_histogram(&mut translator, "otlp.histogram", vec![next], false, &metrics);

        assert_eq!(distribution_names(&events), vec!["otlp.histogram"]);
        let sketch = distribution_sketch(metric_by_name(&events, "otlp.histogram"));
        assert_eq!(sketch.count(), 3);
        assert_eq!(sketch.sum(), Some(30.0));
        assert_eq!(bin_total(sketch), 3);
        assert_eq!(dropped_points(&recorder, "histogram_conversion"), 1);
    }

    #[test]
    fn cumulative_histogram_reset_with_an_unknown_start_time_is_not_a_count_of_zero() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = Metrics::for_tests();
        let mut translator = translator_with_aggregations(&recorder);

        // Without a start time, the second point continues the first. Its count goes down from 100 to 3, which is a
        // reset, and a bucket goes up from 0 to 3. The count delta is negative, not zero, so the guard must not fire.
        let points = vec![
            three_bucket_point([100, 0, 0], 100, 50.0, 0, 2),
            three_bucket_point([0, 3, 0], 3, 20.0, 0, 3),
        ];
        let events = run_histogram(&mut translator, "otlp.histogram", points, false, &metrics);

        assert_eq!(dropped_points(&recorder, "histogram_conversion"), 0);
        assert_eq!(events.len(), 1, "a reset has no count or sum, only the sketch");
        let sketch = distribution_sketch(metric_by_name(&events, "otlp.histogram"));
        assert_eq!(
            sketch.count(),
            3,
            "the count is the total of the positive bucket deltas"
        );
        assert_eq!(bin_total(sketch), 3);
    }

    #[test]
    fn delta_histogram_emits_no_distribution_when_count_is_zero_and_buckets_are_populated() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = Metrics::for_tests();
        let mut translator = translator_with_aggregations(&recorder);

        let point = three_bucket_point([0, 10, 0], 0, 12.5, 1, 2);
        let events = run_histogram(&mut translator, "otlp.histogram", vec![point], true, &metrics);

        assert!(distribution_names(&events).is_empty());
        assert_eq!(events.len(), 2, "expected the count and the reported sum");
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.histogram.count")), 0.0);
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.histogram.sum")), 12.5);
        assert_eq!(dropped_points(&recorder, "histogram_conversion"), 1);
    }

    #[test]
    fn valid_empty_delta_histogram_emits_no_distribution_and_the_same_aggregations() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = Metrics::for_tests();
        let mut translator = translator_with_aggregations(&recorder);

        let empty_with_buckets = three_bucket_point([0, 0, 0], 0, 0.0, 1, 2);
        let without_buckets = OtlpHistogramDataPoint {
            bucket_counts: vec![],
            explicit_bounds: vec![],
            ..three_bucket_point([0, 0, 0], 0, 0.0, 1, 3)
        };
        let events = run_histogram(
            &mut translator,
            "otlp.histogram",
            vec![empty_with_buckets, without_buckets],
            true,
            &metrics,
        );

        assert!(distribution_names(&events).is_empty());
        assert_eq!(events.len(), 4, "expected the count and the sum of each point");
        for name in ["otlp.histogram.count", "otlp.histogram.sum"] {
            assert_eq!(scalar_value(metric_by_name(&events, name)), 0.0);
        }
        assert_eq!(
            dropped_points(&recorder, "histogram_conversion"),
            0,
            "a valid empty point is not a drop"
        );
    }

    #[test]
    fn a_dropped_distribution_does_not_drop_a_valid_sibling_point() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        let metrics = Metrics::for_tests();
        let mut translator = translator_with_aggregations(&recorder);

        let contradictory = three_bucket_point([0, 10, 0], 0, 12.5, 1, 2);
        let valid = three_bucket_point([1, 2, 3], 6, 300.0, 1, 3);
        let events = run_histogram(
            &mut translator,
            "otlp.histogram",
            vec![contradictory, valid],
            true,
            &metrics,
        );

        assert_eq!(distribution_names(&events), vec!["otlp.histogram"]);
        let sketch = distribution_sketch(metric_by_name(&events, "otlp.histogram"));
        assert_eq!(sketch.count(), 6);
        assert_eq!(sketch.sum(), Some(300.0));
        let counts: Vec<f64> = events
            .iter()
            .filter_map(|event| event.try_as_metric())
            .filter(|metric| metric.context().name() == "otlp.histogram.count")
            .map(scalar_value)
            .collect();
        assert_eq!(counts, vec![0.0, 6.0]);
        assert_eq!(dropped_points(&recorder, "histogram_conversion"), 1);
    }

    #[test]
    fn histogram_counters_mode_emits_one_counter_per_bucket() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator.config.with_histogram_mode(HistogramMode::Counters);

        let dp = OtlpHistogramDataPoint {
            count: 6,
            sum: Some(10.0),
            bucket_counts: vec![1, 2, 3],
            explicit_bounds: vec![1.0, 2.0],
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        };

        let events = run_histogram(&mut translator, "otlp.histogram", vec![dp], true, &metrics);
        assert_eq!(events.len(), 3, "expected one counter per explicit bucket");

        // (-inf, 1.0], (1.0, 2.0], (2.0, +inf) with counts 1, 2, 3.
        let expected = [("-inf", "1.0", 1.0), ("1.0", "2.0", 2.0), ("2.0", "inf", 3.0)];
        for (event, (lower, upper, value)) in events.iter().zip(expected) {
            let metric = event.try_as_metric().unwrap();
            assert_eq!(metric.context().name(), "otlp.histogram.bucket");
            assert_eq!(
                metric.context().tags().get_single_tag("lower_bound"),
                Some(format!("lower_bound:{lower}").as_str())
            );
            assert_eq!(
                metric.context().tags().get_single_tag("upper_bound"),
                Some(format!("upper_bound:{upper}").as_str())
            );
            assert_eq!(metric.values(), &MetricValues::counter((1, value)));
        }
    }

    #[test]
    fn histogram_aggregations_emit_count_sum_min_max() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator
            .config
            .with_histogram_mode(HistogramMode::NoBuckets)
            .with_send_histogram_aggregations(true);

        let dp = OtlpHistogramDataPoint {
            count: 6,
            sum: Some(12.0),
            min: Some(0.5),
            max: Some(9.0),
            bucket_counts: vec![1, 2, 3],
            explicit_bounds: vec![1.0, 2.0],
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        };

        // NoBuckets mode emits only the aggregations (count/sum as counters, min/max as gauges for delta).
        let events = run_histogram(&mut translator, "otlp.histogram", vec![dp], true, &metrics);
        assert_eq!(events.len(), 4, "expected count, sum, min, and max aggregations");

        let count = events[0].try_as_metric().unwrap();
        assert_eq!(count.context().name(), "otlp.histogram.count");
        assert_eq!(count.values(), &MetricValues::counter((1, 6.0)));

        let sum = events[1].try_as_metric().unwrap();
        assert_eq!(sum.context().name(), "otlp.histogram.sum");
        assert_eq!(sum.values(), &MetricValues::counter((1, 12.0)));

        let min = events[2].try_as_metric().unwrap();
        assert_eq!(min.context().name(), "otlp.histogram.min");
        assert_eq!(min.values(), &MetricValues::gauge((1, 0.5)));

        let max = events[3].try_as_metric().unwrap();
        assert_eq!(max.context().name(), "otlp.histogram.max");
        assert_eq!(max.values(), &MetricValues::gauge((1, 9.0)));
    }

    #[test]
    fn histogram_distributions_mode_emits_single_sketch() {
        let metrics = Metrics::for_tests();
        // `for_tests` defaults to `HistogramMode::Distributions`.
        let mut translator = OtlpMetricsTranslator::for_tests();

        let dp = OtlpHistogramDataPoint {
            count: 6,
            sum: Some(10.0),
            bucket_counts: vec![1, 2, 3],
            explicit_bounds: vec![1.0, 2.0],
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        };

        let events = run_histogram(&mut translator, "otlp.histogram", vec![dp], true, &metrics);
        assert_eq!(events.len(), 1, "distributions mode emits a single sketch");

        let metric = events[0].try_as_metric().unwrap();
        assert_eq!(metric.context().name(), "otlp.histogram");
        assert_eq!(
            distribution_sketch(metric).count(),
            6,
            "sketch count should match the histogram count"
        );
    }

    #[test]
    fn histogram_cumulative_first_point_emits_nothing() {
        // A cumulative histogram's first point has no previous value to diff against, so neither a
        // sketch nor aggregations can be produced.
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        let dp = OtlpHistogramDataPoint {
            count: 6,
            sum: Some(10.0),
            bucket_counts: vec![1, 2, 3],
            explicit_bounds: vec![1.0, 2.0],
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        };

        let events = run_histogram(&mut translator, "otlp.histogram", vec![dp], false, &metrics);
        assert!(events.is_empty());
    }

    // The translator mirrors the Agent's: it checks neither the minimum nor the maximum of a histogram point before it
    // emits them as the gauges `.min` and `.max`. The encoder drops the non-finite gauges, so none reaches the wire.
    // This test pins the parity with the Agent. A translator-side fix is expected to change these assertions.
    // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L133-L151
    #[test]
    fn delta_histogram_emits_non_finite_extrema_next_to_finite_count_and_sum() {
        for (min, max) in [(f64::INFINITY, f64::NEG_INFINITY), (f64::NAN, 2.0)] {
            let metrics = Metrics::for_tests();
            let mut translator = OtlpMetricsTranslator::for_tests();
            translator.config = translator
                .config
                .with_histogram_mode(HistogramMode::NoBuckets)
                .with_send_histogram_aggregations(true);

            let dp = OtlpHistogramDataPoint {
                count: 2,
                sum: Some(3.0),
                min: Some(min),
                max: Some(max),
                bucket_counts: vec![1, 1],
                explicit_bounds: vec![1.5],
                time_unix_nano: nanos_from_seconds(1),
                ..Default::default()
            };

            let events = run_histogram(&mut translator, "otlp.histogram", vec![dp], true, &metrics);

            assert_eq!(events.len(), 4, "expected count, sum, min and max");
            assert_eq!(scalar_value(metric_by_name(&events, "otlp.histogram.count")), 2.0);
            assert_eq!(scalar_value(metric_by_name(&events, "otlp.histogram.sum")), 3.0);
            let (min_out, max_out) = (
                scalar_value(metric_by_name(&events, "otlp.histogram.min")),
                scalar_value(metric_by_name(&events, "otlp.histogram.max")),
            );
            assert_eq!(min_out.to_bits(), min.to_bits());
            assert_eq!(max_out.to_bits(), max.to_bits());
        }
    }

    // The translator mirrors the Agent's: it checks the sum of a cumulative histogram point and not the difference of two
    // sums, so it emits an overflowing difference as +Inf. The cache keeps the value of the point that overflowed, so the
    // next difference is finite. The encoder drops the +Inf point, so it does not reach the wire. This test pins the
    // parity with the Agent. A translator-side fix is expected to change these assertions.
    // https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L110-L121
    #[test]
    fn cumulative_histogram_sum_difference_that_overflows_emits_infinity_and_then_the_finite_recovery() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator
            .config
            .with_histogram_mode(HistogramMode::NoBuckets)
            .with_send_histogram_aggregations(true);

        // The values are finite, and the difference of the first two does not fit in an `f64`.
        let points = [-1e308, 1e308, 1.5e308]
            .into_iter()
            .zip(1..)
            .map(|(sum, number)| OtlpHistogramDataPoint {
                count: number,
                sum: Some(sum),
                bucket_counts: vec![number],
                start_time_unix_nano: nanos_from_seconds(1),
                time_unix_nano: nanos_from_seconds(1 + number),
                ..Default::default()
            })
            .collect();

        let events = run_histogram(&mut translator, "otlp.histogram", points, false, &metrics);

        let scalars: Vec<(&str, f64)> = events
            .iter()
            .map(|event| {
                let metric = event.try_as_metric().expect("event should be a metric");
                (metric.context().name(), scalar_value(metric))
            })
            .collect();
        // The first point reports nothing. The second reports a count of 1 and the overflowing sum, and the third
        // reports a count of 1 and the finite difference.
        assert_eq!(scalars.len(), 4, "{scalars:?}");
        assert_eq!(scalars[0], ("otlp.histogram.count", 1.0));
        assert_eq!(scalars[1], ("otlp.histogram.sum", f64::INFINITY));
        assert_eq!(scalars[2], ("otlp.histogram.count", 1.0));
        assert_eq!(scalars[3].0, "otlp.histogram.sum");
        assert!((scalars[3].1 - 5e307).abs() < 1e293, "{}", scalars[3].1);
    }

    // Like the Agent, the translator sets the minimum and the maximum of a delta histogram point on its sketch without
    // a finiteness check, so a NaN or an infinity reaches the sketch summary. The encoders skip the sketch point. The
    // `(+Inf, -Inf)` case differs from the Agent, which swaps a minimum above the maximum and sends +Inf for both. ADP
    // keeps the values as they are. The encoders drop the point either way.
    #[test]
    fn delta_histogram_keeps_non_finite_extrema_in_its_sketch() {
        // A minimum above the maximum collapses to the point's minimum, as in
        // `a_sketch_minimum_above_its_maximum_collapses_like_the_agent`.
        let cases = [
            (f64::INFINITY, f64::NEG_INFINITY, f64::INFINITY),
            (f64::NAN, 2.0, 2.0),
            (1.0, f64::NAN, f64::NAN),
        ];
        for (min, max, expected_max) in cases {
            let metrics = Metrics::for_tests();
            let mut translator = OtlpMetricsTranslator::for_tests();

            let dp = OtlpHistogramDataPoint {
                count: 2,
                sum: Some(3.0),
                min: Some(min),
                max: Some(max),
                bucket_counts: vec![1, 1],
                explicit_bounds: vec![1.5],
                time_unix_nano: nanos_from_seconds(1),
                ..Default::default()
            };

            let events = run_histogram(&mut translator, "otlp.histogram", vec![dp], true, &metrics);

            assert_eq!(distribution_names(&events), vec!["otlp.histogram"]);
            let sketch = distribution_sketch(metric_by_name(&events, "otlp.histogram"));
            assert_eq!(sketch.stored_min().to_bits(), min.to_bits(), "min {min}, max {max}");
            assert_eq!(
                sketch.stored_max().to_bits(),
                expected_max.to_bits(),
                "min {min}, max {max}"
            );
            assert_eq!(sketch.stored_sum(), 3.0);
            assert_eq!(sketch.stored_avg(), 1.5);
        }
    }

    // Like the Agent, the translator checks the sum of a cumulative histogram point and not the difference of two sums.
    // So the sketch of an overflowing difference has the sum and the average +Inf, and the next sketch is finite. The
    // encoders skip the first sketch point. This test pins the parity with the Agent.
    // https://github.com/DataDog/datadog-agent/blob/256236cec94fa81bcb902de3e559f3c33b094db8/pkg/opentelemetry-mapping-go/otlp/metrics/default_mapper.go#L469-L474
    #[test]
    fn cumulative_histogram_sum_difference_that_overflows_gives_an_infinite_sketch_sum_and_then_a_finite_sketch() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();

        // The values are finite, and the difference of the first two does not fit in an `f64`.
        let points = [-1e308, 1e308, 1.5e308]
            .into_iter()
            .zip(1..)
            .map(|(sum, number)| OtlpHistogramDataPoint {
                count: number,
                sum: Some(sum),
                bucket_counts: vec![number],
                start_time_unix_nano: nanos_from_seconds(1),
                time_unix_nano: nanos_from_seconds(1 + number),
                ..Default::default()
            })
            .collect();

        let events = run_histogram(&mut translator, "otlp.histogram", points, false, &metrics);

        // The first point reports nothing, and the other two report one sketch each.
        assert_eq!(distribution_names(&events), vec!["otlp.histogram", "otlp.histogram"]);
        let sketches: Vec<&DDSketch> = events
            .iter()
            .map(|event| distribution_sketch(event.try_as_metric().expect("event should be a metric")))
            .collect();
        assert_eq!(sketches[0].count(), 1);
        assert_eq!(sketches[0].stored_sum(), f64::INFINITY);
        assert_eq!(sketches[0].stored_avg(), f64::INFINITY);
        assert_eq!(sketches[1].count(), 1);
        assert!(sketches[1].stored_sum().is_finite(), "{}", sketches[1].stored_sum());
        assert!(
            (sketches[1].stored_sum() - 5e307).abs() < 1e293,
            "{}",
            sketches[1].stored_sum()
        );
        assert_eq!(sketches[1].stored_avg(), sketches[1].stored_sum());
    }

    #[test]
    fn delta_histogram_with_unsorted_bounds_emits_aggregations_and_one_sketch() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator.config.with_send_histogram_aggregations(true);

        // The bounds 2 and 1 are not in order, but the bucket counts match them in number.
        let dp = OtlpHistogramDataPoint {
            count: 3,
            sum: Some(4.0),
            bucket_counts: vec![1, 1, 1],
            explicit_bounds: vec![2.0, 1.0],
            time_unix_nano: nanos_from_seconds(1),
            ..Default::default()
        };

        let events = run_histogram(&mut translator, "otlp.histogram", vec![dp], true, &metrics);

        assert_eq!(events.len(), 3, "expected count, sum and one sketch");
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.histogram.count")), 3.0);
        assert_eq!(scalar_value(metric_by_name(&events, "otlp.histogram.sum")), 4.0);
        assert_eq!(
            distribution_sketch(metric_by_name(&events, "otlp.histogram")).count(),
            3
        );
    }

    // The translator caches the previous values of sums apart from the previous extrema of histograms. A cumulative
    // monotonic sum that has the name of a derived series of a cumulative histogram, `.min`, reports its own
    // differences.
    #[test]
    fn a_sum_named_like_the_minimum_of_a_cumulative_histogram_keeps_its_own_differences() {
        let metrics = Metrics::for_tests();
        let mut translator = OtlpMetricsTranslator::for_tests();
        translator.config = translator.config.with_send_histogram_aggregations(true);

        let histogram_points = [(1, 1.0, 1.0, 1.0), (2, 3.0, 1.0, 2.0), (3, 6.0, 1.0, 3.0)]
            .into_iter()
            .zip(1..)
            .map(|((count, sum, min, max), number)| OtlpHistogramDataPoint {
                count,
                sum: Some(sum),
                min: Some(min),
                max: Some(max),
                bucket_counts: vec![count, 0],
                explicit_bounds: vec![10.0],
                start_time_unix_nano: nanos_from_seconds(1),
                time_unix_nano: nanos_from_seconds(1 + number),
                ..Default::default()
            })
            .collect();
        let sum_points = [10.0, 20.0, 35.0]
            .into_iter()
            .zip(1..)
            .map(|(value, number)| OtlpNumberDataPoint {
                value: Some(OtlpNumberDataPointValue::AsDouble(value)),
                start_time_unix_nano: nanos_from_seconds(1),
                time_unix_nano: nanos_from_seconds(1 + number),
                ..Default::default()
            })
            .collect();

        let mut events = run_histogram(&mut translator, "collide", histogram_points, false, &metrics);
        let context = TranslationContext {
            resource_attributes: &[],
            metrics: &metrics,
        };
        let dims = Dimensions {
            name: "collide.min".to_string(),
            ..Default::default()
        };
        events.extend(translator.map_number_monotonic_metrics(dims, sum_points, &context));

        let total = |name: &str| -> f64 {
            events
                .iter()
                .filter_map(|event| event.try_as_metric())
                .filter(|metric| {
                    metric.context().name() == name && !matches!(metric.values(), MetricValues::Distribution(_))
                })
                .map(scalar_value)
                .sum()
        };
        assert_eq!(total("collide.count"), 2.0);
        assert_eq!(total("collide.sum"), 5.0);
        assert_eq!(total("collide.min"), 25.0);
    }
}
