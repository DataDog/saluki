//! Conversion of OTLP exponential histograms into the sketch representation the intake accepts.

use std::collections::BTreeMap;

use ::ddsketch::canonical::mapping::IndexMapping;
use datadog_protos::metrics::Dogsketch;
use ddsketch::canonical::mapping::LogarithmicMapping;
use ddsketch::canonical::store::DenseStore;
use ddsketch::canonical::DDSketch as CanonicalDDSketch;
use ddsketch::canonical::Store as DdStore;
use ddsketch::DDSketch;
use otlp_protos::opentelemetry::proto::metrics::v1::{
    exponential_histogram_data_point::Buckets as OtlpExponentialHistogramBuckets,
    ExponentialHistogramDataPoint as OtlpExponentialHistogramDataPoint,
};
use saluki_error::{generic_error, GenericError};

// `DenseStore` indexes buckets with `i32`, and the reference implementation with 64-bit integers. `to_store` rejects a
// bucket index past `i32::MAX`, and `check_bucket_boundaries` rejects a bucket at `i32::MAX`, whose upper bound has
// the next index. The reference implementation converts such a bucket when its bounds are finite: at a scale of 22 or
// more.
fn to_store(b: Option<&OtlpExponentialHistogramBuckets>) -> Result<DenseStore, GenericError> {
    let mut store = DenseStore::new();
    if let Some(buckets) = b {
        for (j, &count) in buckets.bucket_counts.iter().enumerate() {
            if count == 0 {
                continue;
            }

            let index = i64::from(buckets.offset) + j as i64;
            let index = i32::try_from(index).map_err(|_| generic_error!("bucket index {} overflows i32", index))?;
            store.add(index, count);
        }
    }
    Ok(store)
}

pub(super) fn exponential_histogram_to_ddsketch(
    dp: &OtlpExponentialHistogramDataPoint, delta: bool,
) -> Result<CanonicalDDSketch<LogarithmicMapping, DenseStore>, GenericError> {
    if !delta {
        return Err(generic_error!("cumulative exponential histograms are not supported"));
    }

    let positive_store = to_store(dp.positive.as_ref())?;
    let negative_store = to_store(dp.negative.as_ref())?;

    // The scale `i32::MIN` has no negation: a wrapping negation leaves it at `i32::MIN`, and gamma rounds to 1, which
    // the mapping rejects. The reference implementation negates the scale as an `int32`, so it drops this sketch too.
    let neg_scale = dp
        .scale
        .checked_neg()
        .ok_or_else(|| generic_error!("scale {} cannot be negated", dp.scale))?;
    let gamma = 2_f64.powf(2_f64.powi(neg_scale));
    let mapping = LogarithmicMapping::new_with_gamma(gamma)
        .map_err(|e| generic_error!("Failed to create index mapping for DDSketch: {}", e))?;

    let mut sketch = CanonicalDDSketch::new(mapping, positive_store, negative_store);
    sketch.add_n(0.0, dp.zero_count);

    Ok(sketch)
}

/// Returns an error if a populated bucket of `store` has a bound that is not finite.
///
/// The remapping reads the bounds of each populated bucket. The bound of an index grows with the index, so only the
/// lowest index and the index after the highest one need a check. A bucket with a bound that is not finite cannot be
/// remapped, so the conversion fails. The reference implementation rejects such a sketch too.
fn check_bucket_boundaries(mapping: &LogarithmicMapping, store: &DenseStore) -> Result<(), GenericError> {
    let (Some(lowest), Some(highest)) = (store.min_index(), store.max_index()) else {
        return Ok(());
    };
    let past_highest = highest
        .checked_add(1)
        .ok_or_else(|| generic_error!("bucket index {} has no upper bound", highest))?;

    for index in [lowest, past_highest] {
        let boundary = mapping.lower_bound(index);
        if !boundary.is_finite() {
            return Err(generic_error!(
                "bucket index {} has a boundary of {}, which cannot be remapped",
                index,
                boundary
            ));
        }
    }

    Ok(())
}

fn remap_store_bins_to_agent_space(
    source_mapping: &LogarithmicMapping, target_mapping: &LogarithmicMapping, store: &DenseStore, sign: i32,
    remapped_counts: &mut BTreeMap<i32, f64>, zeroes: &mut f64,
) -> Result<(), GenericError> {
    const MAX_AGENT_INDEX: i32 = i16::MAX as i32;

    for (index, count) in store.iter_non_zero_bins() {
        let count = count as f64;
        if count <= 0.0 {
            return Err(generic_error!("negative counts are not supported: got {}", count));
        }

        let input_lower_bound = source_mapping.lower_bound(index);
        // Zero has no logarithmic index. Skip a bucket whose lower bound underflows rather than remapping it
        // across the index range. Its observations are lost, as in the reference implementation.
        if input_lower_bound == 0.0 {
            continue;
        }

        // A bucket at `i32::MAX` has no next index. `check_bucket_boundaries` rejects it, but a plain `index + 1`
        // wraps to `i32::MIN` in `optimized-release`, so the upper index is checked here too.
        let input_upper_index = index
            .checked_add(1)
            .ok_or_else(|| generic_error!("bucket index {} has no upper bound", index))?;
        let input_upper_bound = source_mapping.lower_bound(input_upper_index);
        let input_size = input_upper_bound - input_lower_bound;
        let mut output_index = target_mapping.index(input_lower_bound);

        while target_mapping.lower_bound(output_index) < input_upper_bound {
            if output_index >= MAX_AGENT_INDEX {
                return Err(generic_error!(
                    "index value {} exceeds the maximum supported index value ({})",
                    output_index,
                    MAX_AGENT_INDEX
                ));
            }

            let output_lower_bound = target_mapping.lower_bound(output_index);
            let output_upper_bound = target_mapping.lower_bound(output_index + 1);
            let lower_intersection_bound = output_lower_bound.max(input_lower_bound);
            let upper_intersection_bound = output_upper_bound.min(input_upper_bound);
            let intersection_size = upper_intersection_bound - lower_intersection_bound;

            if intersection_size > 0.0 {
                let remapped_count = count * (intersection_size / input_size);
                if output_index <= 0 {
                    *zeroes += remapped_count;
                } else {
                    *remapped_counts.entry(sign * output_index).or_default() += remapped_count;
                }
            }

            output_index += 1;
        }
    }

    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct RemappedSketchSummary {
    min: f64,
    max: f64,
    sum: f64,
}

fn sketch_value_for_key(target_mapping: &LogarithmicMapping, key: i32) -> f64 {
    if key == 0 {
        0.0
    } else if key < 0 {
        -target_mapping.value(-key)
    } else {
        target_mapping.value(key)
    }
}

fn summarize_remapped_counts(
    float_key_counts: &BTreeMap<i32, f64>, target_mapping: &LogarithmicMapping,
) -> Option<RemappedSketchSummary> {
    let mut summary: Option<RemappedSketchSummary> = None;

    for (&key, &count) in float_key_counts {
        if count <= 0.0 {
            continue;
        }

        let value = sketch_value_for_key(target_mapping, key);

        match &mut summary {
            Some(summary) => {
                summary.max = value;
                summary.sum += value * count;
            }
            None => {
                summary = Some(RemappedSketchSummary {
                    min: value,
                    max: value,
                    sum: value * count,
                });
            }
        }
    }

    summary
}

fn convert_float_counts_to_int_counts(
    float_key_counts: BTreeMap<i32, f64>,
) -> Result<(Vec<(i16, u64)>, u64), GenericError> {
    let mut key_counts = Vec::new();
    let mut float_total = 0.0;
    let mut int_total = 0_u64;

    for (key, count) in float_key_counts {
        let key = i16::try_from(key).map_err(|_| generic_error!("bin key {} overflows i16", key))?;
        float_total += count;

        let rounded_total = float_total.round() as u64;
        let rounded = rounded_total.saturating_sub(int_total);
        int_total += rounded;

        if rounded > 0 {
            key_counts.push((key, rounded));
        }
    }

    Ok((key_counts, int_total))
}

fn build_agent_sketch_from_key_counts(
    key_counts: &[(i16, u64)], total_count: u64, summary: Option<RemappedSketchSummary>,
) -> Result<DDSketch, GenericError> {
    // Each bin below holds at most `u16::MAX` observations. The limit bounds the number of bins, and so the memory,
    // that a count can take.
    if total_count > DDSketch::max_observation_count() {
        return Err(generic_error!(
            "sketch count {} exceeds the maximum of {}",
            total_count,
            DDSketch::max_observation_count()
        ));
    }

    let mut dogsketch = Dogsketch::new();
    dogsketch.set_cnt(i64::try_from(total_count).map_err(|_| generic_error!("sketch count overflows i64"))?);

    if total_count == 0 {
        return DDSketch::try_from(dogsketch).map_err(|e| generic_error!("failed to build sketch: {}", e));
    }

    let mut k = Vec::new();
    let mut n = Vec::new();

    for &(key, count) in key_counts {
        let mut remaining = count;
        while remaining > u64::from(u16::MAX) {
            k.push(i32::from(key));
            n.push(u32::from(u16::MAX));
            remaining -= u64::from(u16::MAX);
        }

        if remaining > 0 {
            k.push(i32::from(key));
            n.push(remaining as u32);
        }
    }

    let summary = summary.ok_or_else(|| generic_error!("missing sketch summary for non-empty sketch"))?;

    dogsketch.set_min(summary.min);
    dogsketch.set_max(summary.max);
    dogsketch.set_sum(summary.sum);
    dogsketch.set_avg(summary.sum / total_count as f64);
    dogsketch.set_k(k);
    dogsketch.set_n(n);

    DDSketch::try_from(dogsketch).map_err(|e| generic_error!("failed to build sketch: {}", e))
}

pub(super) fn convert_ddsketch_into_sketch(
    canonical: CanonicalDDSketch<LogarithmicMapping, DenseStore>,
) -> Result<DDSketch, GenericError> {
    let target_mapping = DDSketch::remap_mapping();
    let source_mapping = canonical.mapping();
    check_bucket_boundaries(source_mapping, canonical.positive_store())?;
    check_bucket_boundaries(source_mapping, canonical.negative_store())?;

    let mut remapped_counts = BTreeMap::new();
    let mut zeroes = canonical.zero_count() as f64;

    remap_store_bins_to_agent_space(
        source_mapping,
        &target_mapping,
        canonical.positive_store(),
        1,
        &mut remapped_counts,
        &mut zeroes,
    )?;
    remap_store_bins_to_agent_space(
        source_mapping,
        &target_mapping,
        canonical.negative_store(),
        -1,
        &mut remapped_counts,
        &mut zeroes,
    )?;

    if zeroes != 0.0 {
        *remapped_counts.entry(0).or_default() += zeroes;
    }

    // When the remapping loses every observation of the buckets, the result would be an empty sketch for a point that
    // holds observations, so the sketch is dropped. The reference implementation drops it too, because it cannot
    // compute the maximum of an empty result. A point with no observation at all converts to an empty sketch.
    let has_buckets = !canonical.positive_store().is_empty() || !canonical.negative_store().is_empty();
    if has_buckets && remapped_counts.is_empty() {
        return Err(generic_error!(
            "no observation of the populated buckets can be remapped"
        ));
    }

    let summary = summarize_remapped_counts(&remapped_counts, &target_mapping);
    let (key_counts, total_count) = convert_float_counts_to_int_counts(remapped_counts)?;
    build_agent_sketch_from_key_counts(&key_counts, total_count, summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remapped_summary_uses_target_mapping_values_for_signed_keys() {
        let target_mapping = DDSketch::remap_mapping();
        let mut remapped_counts = BTreeMap::new();
        remapped_counts.insert(-10, 1.5);
        remapped_counts.insert(0, 2.0);
        remapped_counts.insert(12, 3.0);

        let summary = summarize_remapped_counts(&remapped_counts, &target_mapping).expect("summary should exist");
        let expected_min = -target_mapping.value(10);
        let expected_max = target_mapping.value(12);
        let expected_sum = expected_min * 1.5 + expected_max * 3.0;

        assert_eq!(summary.min, expected_min);
        assert_eq!(summary.max, expected_max);
        assert!((summary.sum - expected_sum).abs() < f64::EPSILON);
    }

    #[test]
    fn ddsketch_conversion_splits_coarse_bins_across_multiple_agent_bins() {
        let source_mapping = LogarithmicMapping::new_with_gamma(2.0).expect("source mapping should be valid");
        let mut positive_store = DenseStore::new();
        positive_store.add(0, 256);

        let canonical = CanonicalDDSketch::new(source_mapping, positive_store, DenseStore::new());
        let sketch = convert_ddsketch_into_sketch(canonical).expect("conversion should succeed");

        assert_eq!(sketch.count(), 256);
        assert!(sketch.bin_count() > 1);
        assert!(sketch.min().unwrap() < sketch.max().unwrap());
    }

    fn buckets(offset: i32, bucket_counts: &[u64]) -> Option<OtlpExponentialHistogramBuckets> {
        Some(OtlpExponentialHistogramBuckets {
            offset,
            bucket_counts: bucket_counts.to_vec(),
        })
    }

    fn convert(
        scale: i32, zero_count: u64, positive: Option<OtlpExponentialHistogramBuckets>,
        negative: Option<OtlpExponentialHistogramBuckets>,
    ) -> Result<DDSketch, GenericError> {
        let dp = OtlpExponentialHistogramDataPoint {
            scale,
            zero_count,
            positive,
            negative,
            ..Default::default()
        };
        convert_ddsketch_into_sketch(exponential_histogram_to_ddsketch(&dp, true)?)
    }

    #[test]
    fn bucket_index_past_i32_max_is_an_error() {
        assert!(convert(0, 0, buckets(i32::MAX, &[1, 1]), None).is_err());
    }

    #[test]
    fn highest_bucket_at_i32_max_is_an_error() {
        // The upper bound of the bucket is the lower bound of the next index, which does not exist.
        assert!(convert(0, 0, buckets(i32::MAX, &[1]), None).is_err());
    }

    #[test]
    fn scale_i32_min_is_an_error() {
        assert!(convert(i32::MIN, 1, None, None).is_err());
    }

    #[test]
    fn infinite_boundary_is_an_error() {
        // The lower bound of the bucket is 2^1025, which is +Inf.
        assert!(convert(0, 0, buckets(1025, &[1]), None).is_err());
    }

    #[test]
    fn underflowing_bucket_is_skipped() {
        // Both bounds of the positive bucket, 2^-1100 and 2^-1099, underflow to zero.
        let sketch = convert(0, 0, buckets(-1100, &[2]), buckets(0, &[3])).expect("conversion should succeed");

        assert_eq!(sketch.count(), 3);
        assert!(sketch.bins().iter().all(|bin| bin.key() < 0));
    }

    #[test]
    fn only_underflowing_buckets_is_an_error() {
        assert!(convert(0, 0, buckets(-1100, &[2]), None).is_err());
        assert!(convert(0, 0, None, buckets(-1100, &[2])).is_err());
    }

    #[test]
    fn straddling_underflow_bucket_is_skipped_quickly() {
        // At scale -1, the bucket spans [2^-1076, 2^-1074): its lower bound rounds to zero and its upper bound does
        // not. Remapping it from the index of zero would take about 2^31 iterations.
        let mapping = LogarithmicMapping::new_with_gamma(4.0).expect("mapping should be valid");
        assert_eq!(mapping.lower_bound(-538), 0.0);
        assert!(mapping.lower_bound(-537) > 0.0);

        let sketch = convert(-1, 0, buckets(-538, &[1]), buckets(0, &[3])).expect("conversion should succeed");

        assert_eq!(sketch.count(), 3);
        assert!(sketch.bins().iter().all(|bin| bin.key() < 0));
    }

    #[test]
    fn infinite_gamma_with_a_bucket_at_index_zero_is_an_error() {
        // At scale -10, gamma is 2^1024, which is +Inf. The lower bound of index 0 is NaN, and of index 1 is +Inf.
        assert!(convert(-10, 0, buckets(0, &[3]), None).is_err());
    }

    #[test]
    fn infinite_gamma_with_a_bucket_below_index_zero_is_an_error() {
        // The lower bound of index -1 is zero, and its upper bound, the lower bound of index 0, is NaN.
        assert!(convert(-10, 0, buckets(-1, &[1]), None).is_err());
    }

    #[test]
    fn infinite_gamma_with_only_zero_count_converts() {
        let sketch = convert(-10, 4, None, None).expect("conversion should succeed");

        assert_eq!(sketch.count(), 4);
    }

    #[test]
    fn too_many_observations_is_an_error() {
        let limit = DDSketch::max_observation_count();

        assert_eq!(
            convert(0, limit, None, None)
                .expect("conversion should succeed")
                .count(),
            limit
        );
        assert!(convert(0, limit + 1, None, None).is_err());
        assert!(convert(0, 1 << 62, None, None).is_err());
    }

    #[test]
    fn gamma_of_one_is_an_error() {
        // At scale 60, gamma is 2^(2^-60), which rounds to 1.
        assert!(convert(60, 1, buckets(0, &[1]), None).is_err());
    }
}
