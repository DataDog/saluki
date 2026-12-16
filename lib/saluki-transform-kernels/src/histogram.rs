//! Histogram aggregate statistics and percentile suffix calculation.

use ddsketch::DDSketch;
use saluki_core::data_model::event::metric::{HistogramSummary, Metric, MetricValues, SketchPoints};
use serde::{Deserialize, Serialize};
use stringtheory::MetaString;
use tracing::error;

/// A histogram statistic to calculate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HistogramStatistic {
    /// Total count of values in the histogram.
    Count,

    /// Sum of all values in the histogram.
    Sum,

    /// Minimum value in the histogram.
    Minimum,

    /// Maximum value in the histogram.
    Maximum,

    /// Average value in the histogram.
    Average,

    /// Median value in the histogram.
    Median,

    /// Calculate the given percentile from the histogram.
    Percentile {
        /// Quantile value to calculate, in `[0.0, 1.0]`.
        q: f64,

        /// Suffix to append to the metric name, such as `95percentile`.
        suffix: MetaString,
    },
}

impl HistogramStatistic {
    /// Returns the suffix used for metrics representing this statistic.
    pub fn suffix(&self) -> &str {
        match self {
            HistogramStatistic::Count => "count",
            HistogramStatistic::Sum => "sum",
            HistogramStatistic::Minimum => "min",
            HistogramStatistic::Maximum => "max",
            HistogramStatistic::Average => "avg",
            HistogramStatistic::Median => "median",
            HistogramStatistic::Percentile { suffix, .. } => suffix,
        }
    }

    /// Returns `true` if this statistic should be represented as a rate.
    pub fn is_rate_statistic(&self) -> bool {
        matches!(self, HistogramStatistic::Count)
    }

    /// Returns the value of this statistic from the given histogram summary.
    pub fn value_from_histogram(&self, summary: &HistogramSummary<'_>) -> f64 {
        match self {
            HistogramStatistic::Count => summary.count() as f64,
            HistogramStatistic::Sum => summary.sum(),
            HistogramStatistic::Minimum => summary.min().unwrap_or(0.0),
            HistogramStatistic::Maximum => summary.max().unwrap_or(0.0),
            HistogramStatistic::Average => summary.avg(),
            HistogramStatistic::Median => summary.median().unwrap_or(0.0),
            HistogramStatistic::Percentile { q, .. } => {
                saluki_antithesis::always_ge!(*q, 0.0, "histogram percentile quantile at or above zero");
                saluki_antithesis::always_le!(*q, 1.0, "histogram percentile quantile at or below one");
                summary.quantile(*q).unwrap_or(0.0)
            }
        }
    }
}

enum InvalidPercentile {
    Unparseable(std::num::ParseFloatError),
    OutOfRange,
}

fn parse_percentile(faux_percentile: &str) -> Result<u32, InvalidPercentile> {
    let quantile = faux_percentile.parse::<f64>().map_err(InvalidPercentile::Unparseable)?;
    if !(0.0..=1.0).contains(&quantile) {
        return Err(InvalidPercentile::OutOfRange);
    }
    Ok((quantile * 100.0 + 0.5) as u32)
}

fn percentile_suffix(percentile: u32) -> MetaString {
    format!("{}percentile", percentile).into()
}

/// Statistics to calculate over histograms, and how to copy them to distributions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistogramConfiguration {
    statistics: Vec<HistogramStatistic>,
    copy_to_distribution: bool,
    copy_to_distribution_prefix: String,
}

impl HistogramConfiguration {
    /// Creates a new `HistogramConfiguration` from the aggregates and percentiles to calculate.
    ///
    /// Aggregates name a statistic to compute over each histogram: `count`, `sum`, `min`, `max`, `avg`, or `median`.
    /// Percentiles are expressed in quantile form between `0.0` and `1.0` inclusive. Invalid entries are logged and
    /// skipped.
    pub fn new(
        aggregates: &[String], percentiles: &[String], copy_to_distribution: bool, copy_to_distribution_prefix: String,
    ) -> Self {
        let mut statistics = Vec::new();

        for aggregate in aggregates {
            match aggregate.as_str() {
                "count" => statistics.push(HistogramStatistic::Count),
                "sum" => statistics.push(HistogramStatistic::Sum),
                "min" => statistics.push(HistogramStatistic::Minimum),
                "max" => statistics.push(HistogramStatistic::Maximum),
                "avg" => statistics.push(HistogramStatistic::Average),
                "median" => statistics.push(HistogramStatistic::Median),
                _ => error!(
                    "Configured aggregate '{}' in 'histogram_aggregates' is not implemented, skipping.",
                    aggregate
                ),
            }
        }

        for faux_percentile in percentiles {
            match parse_percentile(faux_percentile) {
                Ok(percentile) => statistics.push(HistogramStatistic::Percentile {
                    q: f64::from(percentile) / 100.0,
                    suffix: percentile_suffix(percentile),
                }),
                Err(InvalidPercentile::Unparseable(e)) => error!(
                    "Could not parse '{}' from 'histogram_percentiles' (skipping): {}",
                    faux_percentile, e
                ),
                Err(InvalidPercentile::OutOfRange) => error!(
                    "'histogram_percentiles' must be between 0 and 1: skipping '{}'.",
                    faux_percentile
                ),
            }
        }

        Self {
            statistics,
            copy_to_distribution,
            copy_to_distribution_prefix,
        }
    }

    /// Returns the metric name suffixes, such as `95percentile`, that valid entries in `percentiles` produce.
    pub fn percentile_suffixes(percentiles: &[String]) -> Vec<MetaString> {
        percentiles
            .iter()
            .filter_map(|faux_percentile| parse_percentile(faux_percentile).ok())
            .map(percentile_suffix)
            .collect()
    }

    /// Creates a configuration from already-parsed statistics.
    pub fn from_statistics(
        statistics: &[HistogramStatistic], copy_to_distribution: bool, copy_to_distribution_prefix: String,
    ) -> Self {
        Self {
            statistics: statistics.to_vec(),
            copy_to_distribution,
            copy_to_distribution_prefix,
        }
    }

    /// Returns the configured aggregate statistics to calculate.
    pub fn statistics(&self) -> &[HistogramStatistic] {
        &self.statistics
    }

    /// Returns `true` if histograms should be copied to distributions.
    pub fn copy_to_distribution(&self) -> bool {
        self.copy_to_distribution
    }

    /// Returns the prefix to prepend to the metric name when copying histograms to distributions.
    pub fn copy_to_distribution_prefix(&self) -> &str {
        &self.copy_to_distribution_prefix
    }
}

/// Copies a histogram metric into a distribution metric, prepending `prefix` when non-empty.
///
/// Returns `None` if `metric` is not a histogram.
pub fn copy_histogram_to_distribution(metric: &Metric, prefix: &str) -> Option<Metric> {
    let MetricValues::Histogram(points) = metric.values() else {
        return None;
    };

    let sketch_points = points
        .into_iter()
        .map(|(ts, hist)| {
            let mut sketch = DDSketch::default();
            for sample in hist.samples() {
                sketch.insert_n(sample.value.into_inner(), sample.weight.0 as u64);
            }
            (ts, sketch)
        })
        .collect::<SketchPoints>();

    let distribution_values = MetricValues::distribution(sketch_points);
    let metric_context = if !prefix.is_empty() {
        metric
            .context()
            .with_name(format!("{}{}", prefix, metric.context().name()))
    } else {
        metric.context().clone()
    };

    Some(Metric::from_parts(
        metric_context,
        distribution_values,
        metric.metadata().clone(),
    ))
}

impl Default for HistogramConfiguration {
    fn default() -> Self {
        Self {
            statistics: vec![
                HistogramStatistic::Maximum,
                HistogramStatistic::Median,
                HistogramStatistic::Average,
                HistogramStatistic::Count,
                HistogramStatistic::Percentile {
                    q: 0.95,
                    suffix: MetaString::from_static("95percentile"),
                },
            ],
            copy_to_distribution: false,
            copy_to_distribution_prefix: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_aggregates_and_percentiles_are_skipped() {
        let to_strings = |values: &[&str]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>();
        let config = HistogramConfiguration::new(
            &to_strings(&["max", "p99", "count"]),
            &to_strings(&["abc", "0.95", "1.1", "-0.1"]),
            false,
            String::new(),
        );

        assert_eq!(
            config.statistics(),
            &[
                HistogramStatistic::Maximum,
                HistogramStatistic::Count,
                HistogramStatistic::Percentile {
                    q: 0.95,
                    suffix: "95percentile".into(),
                },
            ]
        );
    }

    #[test]
    fn all_invalid_entries_leave_no_statistics() {
        let config = HistogramConfiguration::new(&["p99".to_string()], &["abc".to_string()], false, String::new());
        assert!(config.statistics().is_empty());
    }

    #[test]
    fn percentile_suffixes_match_rounding() {
        let config = HistogramConfiguration::new(&[], &["0.299".to_string(), "0.73".to_string()], false, String::new());

        assert_eq!(
            config.statistics(),
            &[
                HistogramStatistic::Percentile {
                    q: 0.30,
                    suffix: "30percentile".into(),
                },
                HistogramStatistic::Percentile {
                    q: 0.73,
                    suffix: "73percentile".into(),
                },
            ]
        );
    }

    #[test]
    fn percentile_suffixes_match_the_emitted_percentile_statistics() {
        let percentiles = ["0.5", "0.299", "abc", "1.5", "-0.1", "0.0", "1.0"].map(String::from);
        let config = HistogramConfiguration::new(&[], &percentiles, false, String::new());

        let emitted = config
            .statistics()
            .iter()
            .map(|statistic| statistic.suffix().to_string())
            .collect::<Vec<_>>();
        let suffixes = HistogramConfiguration::percentile_suffixes(&percentiles)
            .iter()
            .map(|suffix| suffix.to_string())
            .collect::<Vec<_>>();

        assert_eq!(
            suffixes,
            ["50percentile", "30percentile", "0percentile", "100percentile"]
        );
        assert_eq!(suffixes, emitted);
    }
}
