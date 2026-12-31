use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::num::NonZeroUsize;

use saluki_error::{generic_error, ErrorContext as _, GenericError};
use serde::Deserialize;
use stele::{Metric, MetricValue};
use tracing::{error, info, warn};

use self::origins::ExpectedOrigins;
use super::expectations::{AbsentSeries, MetricsExpectations};
use super::join_failures;
use crate::core::template::Template;
use crate::steps::intake::metrics::{
    get_formatted_metric_value, MetricType, NormalizedMetric, NormalizedMetricContext, NormalizedMetrics,
};
use crate::steps::intake::{CollectedData, WrittenCriteria};

mod origins;

/// A metric context and type pair, used for comparing metrics between different sets.
type ContextTypePair<'a> = (&'a NormalizedMetricContext, MetricType);

/// Options for metrics analysis, set in the `metrics` section of a `compare` step.
///
/// The expectations (`min_series`, `series`, `absent` and `origins`) say what each side must hold. The step checks them
/// before it compares the sides, and a known difference never excuses an unmet expectation.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsOptions {
    /// The minimum number of series that each side is expected to hold after the internal-name filter.
    pub min_series: Option<NonZeroUsize>,

    /// Criteria that one series of each side must meet, one entry for each. A tag of a criterion may hold references,
    /// which [`MetricsOptions::fill`] fills in.
    pub series: Vec<WrittenCriteria>,

    /// Series that neither side may hold, by name or name prefix. An empty side holds none, so `absent` alone is not an
    /// expectation: the section must also set `min_series` or `series`.
    pub absent: Vec<AbsentSeries>,

    /// The origins that the metrics of each listed name must have on each side. The step checks the origins of no other
    /// name, so an empty list turns the check off.
    pub origins: Vec<ExpectedOrigins>,

    /// Differences between the series of the sides that are expected, each tagged with the gap and the issue that
    /// explain it.
    ///
    /// A covered series is left out of the comparison. An entry that matches nothing fails the analysis, so that fixing
    /// a gap requires removing its entries.
    pub known_differences: Vec<MetricsKnownDifference>,
}

impl MetricsOptions {
    /// Checks that the section sets an expectation, and that each known difference names a series and is a difference.
    ///
    /// # Errors
    ///
    /// If the section sets no expectation, if an absent series has a name that the internal-name filter removes, if an
    /// `origins` entry is not valid, or if a known difference names no series or pins the same value on both sides, an
    /// error is returned.
    pub fn validate(&self) -> Result<(), String> {
        if self.min_series.is_none() && self.series.is_empty() {
            return Err("'metrics' sets no expectation: set 'min_series' or 'series'".to_string());
        }
        if let Some(absent) = self
            .absent
            .iter()
            .find(|absent| is_internal_telemetry_name(absent.text()))
        {
            return Err(format!(
                "'absent' names '{}', which the internal-name filter removes before the check: no side could hold it",
                absent.text()
            ));
        }
        origins::validate(&self.origins)?;
        for entry in &self.known_differences {
            if entry.names.is_empty() {
                return Err(format!("known difference '{}' names no series", entry.gap));
            }
            if let SeriesDifference::Value { baseline, comparison } = entry.difference {
                if baseline == comparison {
                    return Err(format!(
                        "known difference '{}' sets the same 'baseline' and 'comparison', which is no difference",
                        entry.gap
                    ));
                }
            }
        }
        Ok(())
    }

    /// Fills in the references of the tags of `series` with `fill`.
    ///
    /// # Errors
    ///
    /// If `fill` fails for a tag, its error is returned.
    pub fn fill<E>(&mut self, mut fill: impl FnMut(&Template) -> Result<String, E>) -> Result<(), E> {
        self.series.iter_mut().try_for_each(|series| series.fill(&mut fill))
    }

    /// Returns what each side must hold.
    pub fn expectations(&self) -> MetricsExpectations {
        MetricsExpectations {
            min_series: self.min_series,
            series: self.series.iter().map(|series| series.criteria.clone()).collect(),
            absent: self.absent.clone(),
        }
    }
}

/// A known difference of metrics, set in the `known_differences` of a `compare` step.
///
/// The entry covers exactly one series of each name that it lists. A second series of the same name with the same
/// difference fails the analysis, so that the entry can't hide a series that a regression adds.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricsKnownDifference {
    /// The gap ID that explains the difference, such as `gap/otlp-<what-differs>`.
    pub gap: String,

    /// The number of the GitHub issue that tracks the gap.
    pub issue: u64,

    /// The names of the series that the entry covers.
    pub names: Vec<String>,

    /// The difference of each series.
    pub difference: SeriesDifference,

    /// Why the difference exists.
    pub reason: String,
}

/// How a series differs between the sides.
///
/// A value is a number: the value of a count or a gauge, the value of a rate at its own interval, or the count of a
/// sketch that only one side holds. An entry pins the value on each side that holds the series, so the entry goes stale
/// once a value changes.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SeriesDifference {
    /// Each side holds the series with exactly one type, and the types differ.
    Type,

    /// Both sides hold the series with the same type, and the values differ. A sketch is never covered, because its
    /// count does not describe its bins, sum, minimum and maximum.
    Value { baseline: f64, comparison: f64 },

    /// Only the baseline holds the series: the comparison holds no series of its name and tags, of any type.
    Missing { baseline: f64 },

    /// Only the comparison holds the series: the baseline holds no series of its name and tags, of any type.
    Extra { comparison: f64 },
}

impl SeriesDifference {
    /// Describes the difference of the series `name`, such as ``the value of `a`, with baseline 1 and comparison 2``.
    fn describe(&self, name: &str) -> String {
        match self {
            Self::Type => format!("the type of `{}`", name),
            Self::Value { baseline, comparison } => format!(
                "the value of `{}`, with baseline {} and comparison {}",
                name, baseline, comparison
            ),
            Self::Missing { baseline } => format!("`{}` in the baseline only, with the value {}", name, baseline),
            Self::Extra { comparison } => format!("`{}` in the comparison only, with the value {}", name, comparison),
        }
    }
}

/// The known differences of a case, and the series that each one covers, for each of its names.
struct Coverage<'a> {
    entries: &'a [MetricsKnownDifference],

    /// For each entry, for each of its names, the contexts of the series that the entry covers.
    covered: Vec<Vec<Vec<NormalizedMetricContext>>>,
}

impl<'a> Coverage<'a> {
    fn new(entries: &'a [MetricsKnownDifference]) -> Self {
        let covered = entries
            .iter()
            .map(|entry| vec![Vec::new(); entry.names.len()])
            .collect();
        Self { entries, covered }
    }

    /// Returns `true` if an entry covers the series of `context` with `difference`, and records that each such entry
    /// covers it.
    fn covers(&mut self, context: &NormalizedMetricContext, difference: SeriesDifference) -> bool {
        let mut covered = false;
        for (entry, by_name) in self.entries.iter().zip(&mut self.covered) {
            if entry.difference != difference {
                continue;
            }
            if let Some(index) = entry.names.iter().position(|name| name == context.name()) {
                by_name[index].push(context.clone());
                covered = true;
            }
        }
        covered
    }

    /// Returns a failure for the names that an entry covers no series of (a stale entry), and one for the names that an
    /// entry covers more than one series of.
    fn failures(&self) -> [Option<(GenericError, Vec<String>)>; 2] {
        let mut stale = Vec::new();
        let mut ambiguous = Vec::new();
        for (entry, by_name) in self.entries.iter().zip(&self.covered) {
            for (name, contexts) in entry.names.iter().zip(by_name) {
                let difference = entry.difference.describe(name);
                match contexts.as_slice() {
                    [] => {
                        let action = if entry.difference == SeriesDifference::Type {
                            "Remove it from the case."
                        } else {
                            "Update its values if the difference changed, or remove it from the case."
                        };
                        stale.push(format!(
                            "Known difference for {} (#{}) no longer occurs: {} ({}). {}",
                            entry.gap, entry.issue, difference, entry.reason, action
                        ));
                    }
                    [_] => {}
                    _ => {
                        let mut line = format!(
                            "Known difference for {} (#{}) matches {} series, but covers one series of each name: {}.",
                            entry.gap,
                            entry.issue,
                            contexts.len(),
                            difference
                        );
                        for context in contexts {
                            let _ = write!(line, "\n  - {}", context);
                        }
                        ambiguous.push(line);
                    }
                }
            }
        }
        [
            failure(stale, "known difference(s) no longer occur."),
            failure(ambiguous, "known difference(s) cover more than one series of a name."),
        ]
    }
}

/// Returns a failure that lists `lines`, if there are any, after a message that counts them.
fn failure(lines: Vec<String>, message: &str) -> Option<(GenericError, Vec<String>)> {
    if lines.is_empty() {
        return None;
    }
    for line in &lines {
        error!("{}", line);
    }
    Some((generic_error!("{} {}", lines.len(), message), lines))
}

/// Analyzes metrics for correctness.
pub struct MetricsAnalyzer {
    baseline_metrics: NormalizedMetrics,
    comparison_metrics: NormalizedMetrics,
    options: Option<MetricsOptions>,

    /// The failure of the `origins` check, which reads the collected metrics, because normalized metrics have no origin.
    unmet_origins: Option<(GenericError, Vec<String>)>,
}

impl MetricsAnalyzer {
    /// Creates a new `MetricsAnalyzer` instance with the given baseline/comparison data.
    ///
    /// When `options` are set, each side must meet their expectations. The sides are compared whether they meet them or
    /// not.
    pub fn new(
        baseline_data: &CollectedData, comparison_data: &CollectedData, options: Option<MetricsOptions>,
    ) -> Result<Self, GenericError> {
        let baseline_metrics = normalize(baseline_data.metrics(), options.is_some())
            .error_context("Failed to normalize baseline metrics.")?;

        let comparison_metrics = normalize(comparison_data.metrics(), options.is_some())
            .error_context("Failed to normalize comparison metrics.")?;

        let unmet_origins = options
            .as_ref()
            .and_then(|options| origins::check(&options.origins, baseline_data.metrics(), comparison_data.metrics()));

        Ok(Self {
            baseline_metrics,
            comparison_metrics,
            options,
            unmet_origins,
        })
    }

    /// Analyzes the raw metrics from both the baseline and comparison targets, comparing them to one another.
    ///
    /// # Errors
    ///
    /// If analysis fails, an error will be returned with specific details and the full list of mismatches.
    pub fn run_analysis(self) -> Result<(), (GenericError, Vec<String>)> {
        let mut baseline_metrics = self.baseline_metrics;
        let mut comparison_metrics = self.comparison_metrics;

        info!(
            "Analyzing {} unfiltered metrics from baseline target, and {} unfiltered metrics from comparison target.",
            baseline_metrics.len(),
            comparison_metrics.len()
        );

        // Filter out internal telemetry metrics.
        filter_internal_telemetry_metrics(&mut baseline_metrics, &mut comparison_metrics);

        // Each side must hold what the case expects: two sides that hold only internal telemetry are equal once it's
        // filtered out. An unmet expectation does not stop the comparison, so the failure reports both, with the
        // expectations first.
        let unmet = self.options.as_ref().and_then(|options| {
            options
                .expectations()
                .check(&baseline_metrics, &comparison_metrics)
                .err()
        });

        // A known difference takes the series that it covers out of the comparison, so that the other series are still
        // compared by value.
        let known_differences = self
            .options
            .map(|options| options.known_differences)
            .unwrap_or_default();
        let mut coverage = Coverage::new(&known_differences);
        remove_known_type_differences(&mut baseline_metrics, &mut comparison_metrics, &mut coverage);
        remove_known_one_sided_series(&mut baseline_metrics, &mut comparison_metrics, &mut coverage);
        remove_known_value_differences(&mut baseline_metrics, &mut comparison_metrics, &mut coverage);

        // Every difference is reported: an unmet expectation, or a series on one side only, does not stop the
        // comparison of the values of the series that both sides hold. A known difference that matched nothing is
        // stale: its gap is fixed, the difference changed, or the entry is wrong.
        let [stale, ambiguous] = coverage.failures();
        join_failures([
            unmet,
            self.unmet_origins,
            compare_metric_contexts(&baseline_metrics, &comparison_metrics).err(),
            compare_metric_values(&baseline_metrics, &comparison_metrics).err(),
            stale,
            ambiguous,
        ])
    }
}

/// Removes from both sides each series whose type differs between them, when a known difference covers it.
///
/// A series has a type difference when each side holds its context with exactly one type, and the two differ. A side
/// that holds the context with another type as well has an unexpected series, which stays and fails the comparison.
fn remove_known_type_differences(
    baseline_metrics: &mut NormalizedMetrics, comparison_metrics: &mut NormalizedMetrics, coverage: &mut Coverage<'_>,
) {
    let (baseline_only, comparison_only) = context_differences(baseline_metrics, comparison_metrics);
    let is_single_type = |metrics: &NormalizedMetrics, context: &NormalizedMetricContext| {
        metrics
            .metrics()
            .iter()
            .filter(|metric| metric.context() == context)
            .take(2)
            .count()
            == 1
    };
    let mut known = HashSet::new();
    for baseline_metric in &baseline_only {
        let context = baseline_metric.context();
        if !is_single_type(baseline_metrics, context) || !is_single_type(comparison_metrics, context) {
            continue;
        }
        for comparison_metric in comparison_only.iter().filter(|other| other.context() == context) {
            if coverage.covers(context, SeriesDifference::Type) {
                info!(
                    "Known difference: '{}' is a {} in the baseline and a {} in the comparison.",
                    context,
                    baseline_metric.value_type(),
                    comparison_metric.value_type()
                );
                known.insert(context.clone());
            }
        }
    }

    baseline_metrics.remove_matching(|metric| known.contains(metric.context()));
    comparison_metrics.remove_matching(|metric| known.contains(metric.context()));
}

/// Removes each series that only one side holds, when a known difference covers it.
///
/// A series is on one side only when the other side holds no series of its context, of any type.
fn remove_known_one_sided_series(
    baseline_metrics: &mut NormalizedMetrics, comparison_metrics: &mut NormalizedMetrics, coverage: &mut Coverage<'_>,
) {
    let known_in_baseline = known_one_sided_series(baseline_metrics, comparison_metrics, coverage, |value| {
        SeriesDifference::Missing { baseline: value }
    });
    let known_in_comparison = known_one_sided_series(comparison_metrics, baseline_metrics, coverage, |value| {
        SeriesDifference::Extra { comparison: value }
    });

    baseline_metrics
        .remove_matching(|metric| known_in_baseline.contains(&(metric.context().clone(), metric.value_type())));
    comparison_metrics
        .remove_matching(|metric| known_in_comparison.contains(&(metric.context().clone(), metric.value_type())));
}

/// Returns the series of `side` whose context `other` does not hold, that a known difference covers with the
/// difference that `difference` makes of the value of the series.
fn known_one_sided_series(
    side: &NormalizedMetrics, other: &NormalizedMetrics, coverage: &mut Coverage<'_>,
    difference: impl Fn(f64) -> SeriesDifference,
) -> HashSet<(NormalizedMetricContext, MetricType)> {
    let other_contexts = other
        .metrics()
        .iter()
        .map(|metric| metric.context())
        .collect::<HashSet<_>>();
    let mut known = HashSet::new();
    for metric in side.metrics() {
        if other_contexts.contains(metric.context()) {
            continue;
        }
        let difference = difference(pinned_value(metric.normalized_value()));
        if coverage.covers(metric.context(), difference) {
            info!(
                "Known difference: {}.",
                difference.describe(&metric.context().to_string())
            );
            known.insert((metric.context().clone(), metric.value_type()));
        }
    }
    known
}

/// Removes from both sides each series whose value differs between them, when a known difference covers it.
///
/// A series has a value difference when both sides hold its context with the same type, and the values differ. A rate
/// whose interval differs, or a sketch, has no value difference that an entry can cover. A sketch is more than its
/// count, so pinning the count would hide a change in its bins, sum, minimum or maximum.
fn remove_known_value_differences(
    baseline_metrics: &mut NormalizedMetrics, comparison_metrics: &mut NormalizedMetrics, coverage: &mut Coverage<'_>,
) {
    let comparison_by_pair = comparison_metrics
        .metrics()
        .iter()
        .map(|metric| ((metric.context(), metric.value_type()), metric))
        .collect::<HashMap<_, _>>();
    let mut known = HashSet::new();
    for baseline_metric in baseline_metrics.metrics() {
        let Some(comparison_metric) =
            comparison_by_pair.get(&(baseline_metric.context(), baseline_metric.value_type()))
        else {
            continue;
        };
        let (baseline_value, comparison_value) =
            (baseline_metric.normalized_value(), comparison_metric.normalized_value());
        if baseline_value == comparison_value {
            continue;
        }
        match (baseline_value, comparison_value) {
            (MetricValue::Rate { interval: a, .. }, MetricValue::Rate { interval: b, .. }) if a != b => continue,
            (MetricValue::Sketch { .. }, _) | (_, MetricValue::Sketch { .. }) => continue,
            _ => {}
        }
        let difference = SeriesDifference::Value {
            baseline: pinned_value(baseline_value),
            comparison: pinned_value(comparison_value),
        };
        if coverage.covers(baseline_metric.context(), difference) {
            info!(
                "Known difference: '{}' is {} in the baseline and {} in the comparison.",
                baseline_metric.context(),
                get_formatted_metric_value(baseline_value),
                get_formatted_metric_value(comparison_value)
            );
            known.insert((baseline_metric.context().clone(), baseline_metric.value_type()));
        }
    }

    for metrics in [baseline_metrics, comparison_metrics] {
        metrics.remove_matching(|metric| known.contains(&(metric.context().clone(), metric.value_type())));
    }
}

/// Returns the value of a series as a known difference pins it: a number, read at its own interval for a rate, or the
/// count of a sketch.
fn pinned_value(value: &MetricValue) -> f64 {
    match value {
        MetricValue::Count { value } | MetricValue::Gauge { value } | MetricValue::Rate { value, .. } => *value,
        MetricValue::Sketch { sketch } => sketch.count() as f64,
    }
}

const SAMPLE_MISMATCH_LIMIT: usize = 5;

/// Normalizes the metrics of one side.
///
/// A side that holds no metrics is an error, unless the case sets expectations: they report what the side lacks.
fn normalize(metrics: &[Metric], has_expectations: bool) -> Result<NormalizedMetrics, GenericError> {
    if metrics.is_empty() && has_expectations {
        return Ok(NormalizedMetrics::from_stele_metrics(metrics).0);
    }
    NormalizedMetrics::try_from_stele_metrics(metrics)
}

/// Returns the differences, if any, between two sets of normalized metrics.
///
/// Compares both context and type, so metrics with the same name but different types
/// (for example, Count vs Rate) are treated as different metrics.
///
/// Returns two vectors, the first containing the metrics whose (context, type) pair is only present in the left set,
/// and the second containing the metrics whose pair is only present in the right set. Both vectors are sorted by
/// context, and then type, in ascending order.
/// If there are no differences, both vectors will be empty.
fn context_differences<'a>(
    left: &'a NormalizedMetrics, right: &'a NormalizedMetrics,
) -> (Vec<&'a NormalizedMetric>, Vec<&'a NormalizedMetric>) {
    let pair = |metric: &'a NormalizedMetric| -> ContextTypePair<'a> { (metric.context(), metric.value_type()) };
    let pairs = |metrics: &'a NormalizedMetrics| metrics.metrics().iter().map(pair).collect::<HashSet<_>>();
    let only = |metrics: &'a NormalizedMetrics, others: &HashSet<ContextTypePair<'a>>| {
        let mut only = metrics
            .metrics()
            .iter()
            .filter(|metric| !others.contains(&pair(metric)))
            .collect::<Vec<_>>();
        only.sort_unstable_by(|a, b| pair(a).cmp(&pair(b)));
        only
    };

    (only(left, &pairs(right)), only(right, &pairs(left)))
}

/// Compares the unique set of (context, type) pairs emitted by the baseline and comparison targets.
///
/// # Errors
///
/// If either target emitted a pair the other one didn't, an error is returned along with details listing every
/// mismatched pair, grouped into a baseline-only section and a comparison-only section. Each pair is listed with its
/// value, or the count of a sketch.
fn compare_metric_contexts(
    baseline_metrics: &NormalizedMetrics, comparison_metrics: &NormalizedMetrics,
) -> Result<(), (GenericError, Vec<String>)> {
    let (baseline_only, comparison_only) = context_differences(baseline_metrics, comparison_metrics);

    if baseline_only.is_empty() && comparison_only.is_empty() {
        return Ok(());
    }

    // The details are the only machine-readable record of _which_ metrics differed, so they carry both directions in
    // full, even when the inline copy in `result.json` ends up capped.
    let mut details = Vec::with_capacity(baseline_only.len() + comparison_only.len() + 3);
    details.push(format!(
        "Mismatch in metrics pairs: {} only in baseline, {} only in comparison.",
        baseline_only.len(),
        comparison_only.len()
    ));

    let describe = |metric: &NormalizedMetric| {
        let value = pinned_value(metric.normalized_value());
        let label = match metric.normalized_value() {
            MetricValue::Sketch { .. } => "count",
            _ => "value",
        };
        format!(
            "  - {} (type: {}, {}: {})",
            metric.context(),
            metric.value_type(),
            label,
            value
        )
    };
    details.push(format!(
        "Metrics in baseline but not in comparison ({}):",
        baseline_only.len()
    ));
    details.extend(baseline_only.iter().map(|metric| describe(metric)));

    details.push(format!(
        "Metrics in comparison but not in baseline ({}):",
        comparison_only.len()
    ));
    details.extend(comparison_only.iter().map(|metric| describe(metric)));

    error!("Mismatch in unique metrics between baseline and comparison!");
    for detail in &details {
        error!("{}", detail);
    }

    Err((
        generic_error!("Mismatch in metrics pairs between baseline and comparison."),
        details,
    ))
}

/// Compares the series that both sides hold by normalized value. For a gauge, it also compares the values at the latest
/// timestamp, without regard to arrival order.
fn compare_metric_values(
    baseline_metrics: &NormalizedMetrics, comparison_metrics: &NormalizedMetrics,
) -> Result<(), (GenericError, Vec<String>)> {
    let mut mismatched_count = 0;
    let mut samples: Vec<String> = Vec::new();
    let mut all_details: Vec<String> = Vec::new();

    // Only the series that both sides hold are compared by value. `compare_metric_contexts` reports the others.
    let comparison_by_pair = comparison_metrics
        .metrics()
        .iter()
        .map(|metric| ((metric.context(), metric.value_type()), metric))
        .collect::<HashMap<_, _>>();
    for baseline_metric in baseline_metrics.metrics() {
        let Some(comparison_metric) =
            comparison_by_pair.get(&(baseline_metric.context(), baseline_metric.value_type()))
        else {
            continue;
        };
        let baseline_value = baseline_metric.normalized_value();
        let comparison_value = comparison_metric.normalized_value();
        let baseline_points = baseline_metric.gauge_values_at_latest_timestamp();
        let comparison_points = comparison_metric.gauge_values_at_latest_timestamp();
        let points_differ = !same_values(baseline_points.as_deref(), comparison_points.as_deref());

        if baseline_value != comparison_value || points_differ {
            mismatched_count += 1;

            error!("Found mismatched metric '{}':", baseline_metric.context());
            warn!(
                "  Baseline: {}",
                get_formatted_metric_values(baseline_metric, baseline_value)
            );
            warn!(
                "  Comparison: {}",
                get_formatted_metric_values(comparison_metric, comparison_value)
            );

            let mut detail = format!(
                "  {}\n    baseline:    {}\n    comparison:  {}",
                baseline_metric.context(),
                get_formatted_metric_values(baseline_metric, baseline_value),
                get_formatted_metric_values(comparison_metric, comparison_value),
            );
            if let (true, Some(baseline_points), Some(comparison_points)) =
                (points_differ, &baseline_points, &comparison_points)
            {
                warn!(
                    "  Gauge values at the latest timestamp: {:?} in the baseline, {:?} in the comparison.",
                    baseline_points, comparison_points
                );
                let _ = write!(
                    detail,
                    "\n    gauge values at the latest timestamp: {:?} in the baseline, {:?} in the comparison",
                    baseline_points, comparison_points
                );
            }
            all_details.push(detail.clone());
            if samples.len() < SAMPLE_MISMATCH_LIMIT {
                samples.push(detail);
            }
        }
    }

    if mismatched_count == 0 {
        Ok(())
    } else {
        let mut msg = format!(
            "{} metrics from baseline and comparison did not match.",
            mismatched_count
        );
        msg.push_str(&format!("\n  (showing {} of {})", samples.len(), mismatched_count));
        for sample in samples {
            msg.push('\n');
            msg.push_str(&sample);
        }
        Err((generic_error!("{}", msg), all_details))
    }
}

/// Returns whether two sorted lists of gauge values are the same. Each pair of values uses the approximate equality of
/// [`MetricValue`].
fn same_values(a: Option<&[f64]>, b: Option<&[f64]>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(a, b)| MetricValue::Gauge { value: *a } == MetricValue::Gauge { value: *b })
        }
        (a, b) => a.is_none() && b.is_none(),
    }
}

fn filter_internal_telemetry_metrics(
    baseline_metrics: &mut NormalizedMetrics, comparison_metrics: &mut NormalizedMetrics,
) {
    let baseline_filtered_metrics = baseline_metrics.remove_matching(is_internal_telemetry);
    let comparison_filtered_metrics = comparison_metrics.remove_matching(is_internal_telemetry);

    info!(
        "Filtered {} internal telemetry metric(s) from baseline, and {} internal telemetry metric(s) from comparison.",
        baseline_filtered_metrics.len(),
        comparison_filtered_metrics.len()
    );
}

fn is_internal_telemetry(metric: &NormalizedMetric) -> bool {
    is_internal_telemetry_name(metric.context().name())
}

/// Returns `true` if `name` is the name of a metric that a side sends about itself, which `compare` does not compare.
pub(crate) fn is_internal_telemetry_name(name: &str) -> bool {
    name.starts_with("datadog.")
        || name.starts_with("n_o_i_n_d_e_x")
        || name.starts_with("system.")
        || name.starts_with("docker.")
        || name.starts_with("container.")
        || name == "ntp.offset"
}

fn get_formatted_metric_values(metric: &NormalizedMetric, value: &MetricValue) -> String {
    let collapsed_value = get_formatted_metric_value(value);

    let mut raw_values = Vec::new();
    for (ts, raw_value) in metric.raw_values() {
        raw_values.push(format!("({} => {})", ts, get_formatted_metric_value(raw_value)));
    }

    format!("{} (raw: {})", collapsed_value, raw_values.join(", "))
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};
    use stele::Metric;

    use super::{compare_metric_contexts, AbsentSeries, MetricsAnalyzer, MetricsOptions};
    use crate::steps::intake::metrics::NormalizedMetrics;

    fn metrics(entries: &[(&str, &[&str], &str)]) -> NormalizedMetrics {
        valued(
            &entries
                .iter()
                .map(|(name, tags, mtype)| (*name, *tags, *mtype, 1.0))
                .collect::<Vec<_>>(),
        )
    }

    fn valued(entries: &[(&str, &[&str], &str, f64)]) -> NormalizedMetrics {
        pointed(
            &entries
                .iter()
                .map(|(name, tags, mtype, value)| {
                    (*name, *tags, json!({"mtype": mtype, "value": value, "interval": 10}))
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Builds metrics of one point each, from the name, the tags and the point of each.
    fn pointed(entries: &[(&str, &[&str], Value)]) -> NormalizedMetrics {
        let metrics = entries
            .iter()
            .map(|(name, tags, point)| {
                serde_json::from_value::<Metric>(json!({
                    "context": {
                        "name": name,
                        "tags": tags,
                    },
                    "values": [[10, point]],
                }))
                .expect("metric should deserialize")
            })
            .collect::<Vec<_>>();

        NormalizedMetrics::try_from_stele_metrics(&metrics).expect("metrics should normalize")
    }

    /// The `metrics` section of a case that expects `known.series` to be a count in the baseline and a gauge in the
    /// comparison.
    const KNOWN_TYPE_DIFFERENCE: &str = "{min_series: 1, known_differences: [{gap: gap/as-gauge, issue: 1, \
        names: [known.series], difference: type, reason: a gauge in the comparison}]}";

    fn analyze(
        baseline: NormalizedMetrics, comparison: NormalizedMetrics, options: &str,
    ) -> Result<(), (String, Vec<String>)> {
        let options = serde_saphyr::from_str::<MetricsOptions>(options).expect("options should parse");
        options.validate().expect("options should be valid");
        MetricsAnalyzer {
            baseline_metrics: baseline,
            comparison_metrics: comparison,
            options: Some(options),
            unmet_origins: None,
        }
        .run_analysis()
        .map_err(|(error, details)| (error.to_string(), details))
    }

    /// The baseline of the cases below: the series with the known difference as a count, and a second series.
    fn baseline() -> NormalizedMetrics {
        valued(&[
            ("known.series", &[], "Count", 30.0),
            ("value.series", &[], "Count", 15.0),
        ])
    }

    #[test]
    fn a_known_type_difference_leaves_the_other_series_compared() {
        let matching = valued(&[
            ("known.series", &[], "Gauge", 3.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        assert_eq!(analyze(baseline(), matching, KNOWN_TYPE_DIFFERENCE), Ok(()));

        // The second series changes, and the known difference of the first one does not hide it.
        let regressed = valued(&[
            ("known.series", &[], "Gauge", 3.0),
            ("value.series", &[], "Count", 16.0),
        ]);
        let (error, details) = analyze(baseline(), regressed, KNOWN_TYPE_DIFFERENCE).unwrap_err();
        assert!(
            error.contains("1 metrics from baseline and comparison did not match"),
            "{}",
            error
        );
        assert_eq!(details.len(), 1, "{:?}", details);
        assert!(details[0].contains("value.series"), "{}", details[0]);
        assert!(details[0].contains("baseline:    count(15)"), "{}", details[0]);
        assert!(details[0].contains("comparison:  count(16)"), "{}", details[0]);
    }

    #[test]
    fn a_known_type_difference_covers_only_the_named_series() {
        let comparison = valued(&[
            ("known.series", &[], "Gauge", 3.0),
            ("value.series", &[], "Gauge", 15.0),
        ]);

        let (error, details) = analyze(baseline(), comparison, KNOWN_TYPE_DIFFERENCE).unwrap_err();
        assert_eq!(error, "Mismatch in metrics pairs between baseline and comparison.");
        assert!(
            details.contains(&"  - value.series (type: count, value: 15)".to_string()),
            "{:?}",
            details
        );
        assert!(
            !details.iter().any(|line| line.contains("known.series")),
            "{:?}",
            details
        );
    }

    #[test]
    fn a_known_type_difference_keeps_an_unexpected_type_of_the_series() {
        // The comparison also holds a rate of the series, and the known difference does not hide it.
        let extra_in_comparison = valued(&[
            ("known.series", &[], "Gauge", 3.0),
            ("known.series", &[], "Rate", 3.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        let (error, details) = analyze(baseline(), extra_in_comparison, KNOWN_TYPE_DIFFERENCE).unwrap_err();
        assert!(
            error.starts_with("Mismatch in metrics pairs between baseline and comparison."),
            "{}",
            error
        );
        assert!(
            details.contains(&"  - known.series (type: rate, value: 3)".to_string()),
            "{:?}",
            details
        );

        // The same holds when the baseline holds the extra type.
        let extra_in_baseline = valued(&[
            ("known.series", &[], "Count", 30.0),
            ("known.series", &[], "Rate", 30.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        let comparison = valued(&[
            ("known.series", &[], "Gauge", 3.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        let (error, details) = analyze(extra_in_baseline, comparison, KNOWN_TYPE_DIFFERENCE).unwrap_err();
        assert!(
            error.starts_with("Mismatch in metrics pairs between baseline and comparison."),
            "{}",
            error
        );
        assert!(
            details.contains(&"  - known.series (type: rate, value: 30)".to_string()),
            "{:?}",
            details
        );
    }

    #[test]
    fn a_known_type_difference_that_no_longer_occurs_is_stale() {
        let fixed = valued(&[
            ("known.series", &[], "Count", 30.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        let (error, details) = analyze(baseline(), fixed, KNOWN_TYPE_DIFFERENCE).unwrap_err();
        assert_eq!(error, "1 known difference(s) no longer occur.");
        assert!(details[0].contains("gap/as-gauge (#1)"), "{:?}", details);

        // A series that one side lost is not a type difference: the entry is stale, and the loss still fails.
        let lost = valued(&[("value.series", &[], "Count", 15.0)]);
        let (error, details) = analyze(baseline(), lost, KNOWN_TYPE_DIFFERENCE).unwrap_err();
        assert_eq!(
            error,
            "Mismatch in metrics pairs between baseline and comparison.\n1 known difference(s) no longer occur."
        );
        assert!(
            details.contains(&"  - known.series (type: count, value: 30)".to_string()),
            "{:?}",
            details
        );
        assert!(
            details.iter().any(|line| line.contains("gap/as-gauge (#1)")),
            "{:?}",
            details
        );
    }

    #[test]
    fn a_known_type_difference_is_stale_for_each_named_series_that_no_longer_differs() {
        let options =
            "{min_series: 1, known_differences: [{gap: gap/as-gauge, issue: 1, names: [known.series, value.series], \
            difference: type, reason: a gauge in the comparison}]}";
        let comparison = valued(&[
            ("known.series", &[], "Gauge", 3.0),
            ("value.series", &[], "Count", 15.0),
        ]);

        let (error, details) = analyze(baseline(), comparison, options).unwrap_err();
        assert_eq!(error, "1 known difference(s) no longer occur.");
        assert_eq!(details.len(), 1, "{:?}", details);
        assert!(details[0].contains("the type of `value.series`"), "{}", details[0]);
    }

    #[test]
    fn a_series_on_one_side_only_leaves_the_other_series_compared() {
        let baseline = valued(&[
            ("known.series", &[], "Count", 30.0),
            ("lost.series", &[], "Count", 1.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        let comparison = valued(&[
            ("extra.series", &[], "Count", 1.0),
            ("known.series", &[], "Gauge", 3.0),
            ("value.series", &[], "Count", 16.0),
        ]);

        let (error, details) = analyze(baseline, comparison, KNOWN_TYPE_DIFFERENCE).unwrap_err();
        assert!(
            error.starts_with(
                "Mismatch in metrics pairs between baseline and comparison.\n1 metrics from baseline and comparison \
                 did not match."
            ),
            "{}",
            error
        );
        for expected in [
            "  - lost.series (type: count, value: 1)",
            "  - extra.series (type: count, value: 1)",
        ] {
            assert!(details.contains(&expected.to_string()), "{:?}", details);
        }
        assert!(
            details
                .iter()
                .any(|line| line.contains("value.series") && line.contains("comparison:  count(16)")),
            "{:?}",
            details
        );
        assert!(
            !details.iter().any(|line| line.contains("known.series")),
            "{:?}",
            details
        );
    }

    /// The `metrics` section of a case that expects `value.series` to be a count of 15 in the baseline and of 16 in the
    /// comparison.
    const KNOWN_VALUE_DIFFERENCE: &str = "{min_series: 1, known_differences: [{gap: gap/count-differs, issue: 2, \
        names: [value.series], difference: {value: {baseline: 15, comparison: 16}}, \
        reason: the comparison counts one more}]}";

    /// The stale line of `KNOWN_VALUE_DIFFERENCE`.
    const STALE_VALUE_DIFFERENCE: &str = "Known difference for gap/count-differs (#2) no longer occurs: the value of \
        `value.series`, with baseline 15 and comparison 16 (the comparison counts one more). Update its values if the \
        difference changed, or remove it from the case.";

    /// Builds one gauge from its points, each a timestamp and a value.
    fn gauge_points(points: &[(u64, f64)]) -> NormalizedMetrics {
        let metric = serde_json::from_value::<Metric>(json!({
            "context": {"name": "tied.gauge", "tags": []},
            "values": points
                .iter()
                .map(|(ts, value)| json!([ts, {"mtype": "Gauge", "value": value}]))
                .collect::<Vec<_>>(),
        }))
        .expect("metric should deserialize");
        NormalizedMetrics::try_from_stele_metrics(&[metric]).expect("metrics should normalize")
    }

    #[test]
    fn a_gauge_compares_its_values_at_the_latest_timestamp_without_regard_to_order() {
        let baseline = || gauge_points(&[(10, 9.0), (20, 1.0), (20, 2.0)]);

        // The tied points arrive in the other order, and the comparison passes.
        assert_eq!(
            analyze(
                baseline(),
                gauge_points(&[(20, 2.0), (20, 1.0), (10, 9.0)]),
                "{min_series: 1}"
            ),
            Ok(())
        );

        // The comparison drops, changes or duplicates the smaller tied point. Both sides normalize to 2, but the tied
        // values differ.
        for (comparison, shown) in [
            (
                gauge_points(&[(10, 9.0), (20, 2.0)]),
                "[1.0, 2.0] in the baseline, [2.0] in the comparison",
            ),
            (
                gauge_points(&[(10, 9.0), (20, 1.5), (20, 2.0)]),
                "[1.0, 2.0] in the baseline, [1.5, 2.0] in the comparison",
            ),
            (
                gauge_points(&[(10, 9.0), (20, 2.0), (20, 2.0)]),
                "[1.0, 2.0] in the baseline, [2.0, 2.0] in the comparison",
            ),
        ] {
            let (error, details) = analyze(baseline(), comparison, "{min_series: 1}").unwrap_err();
            assert!(
                error.starts_with("1 metrics from baseline and comparison did not match."),
                "{}",
                error
            );
            assert!(
                details[0].contains(&format!("gauge values at the latest timestamp: {}", shown)),
                "{}",
                details[0]
            );
        }

        // A tied value within the tolerance of the value comparison matches.
        assert_eq!(
            analyze(
                baseline(),
                gauge_points(&[(10, 9.0), (20, 1.0 + 1e-12), (20, 2.0)]),
                "{min_series: 1}"
            ),
            Ok(())
        );

        // A point dropped at an earlier timestamp does not matter.
        assert_eq!(
            analyze(baseline(), gauge_points(&[(20, 1.0), (20, 2.0)]), "{min_series: 1}"),
            Ok(())
        );
    }

    #[test]
    fn a_value_difference_fails_unless_a_known_difference_pins_it() {
        let comparison = || {
            valued(&[
                ("known.series", &[], "Count", 30.0),
                ("value.series", &[], "Count", 16.0),
            ])
        };

        let (error, details) = analyze(baseline(), comparison(), "{min_series: 1}").unwrap_err();
        assert!(
            error.starts_with("1 metrics from baseline and comparison did not match."),
            "{}",
            error
        );
        assert!(details[0].contains("value.series"), "{:?}", details);

        assert_eq!(analyze(baseline(), comparison(), KNOWN_VALUE_DIFFERENCE), Ok(()));

        // The other series changes, and the known difference of the first one does not hide it.
        let regressed = valued(&[
            ("known.series", &[], "Count", 31.0),
            ("value.series", &[], "Count", 16.0),
        ]);
        let (error, details) = analyze(baseline(), regressed, KNOWN_VALUE_DIFFERENCE).unwrap_err();
        assert!(
            error.starts_with("1 metrics from baseline and comparison did not match."),
            "{}",
            error
        );
        assert_eq!(details.len(), 1, "{:?}", details);
        assert!(details[0].contains("known.series"), "{}", details[0]);
    }

    #[test]
    fn a_known_value_difference_that_no_longer_occurs_or_changes_is_stale() {
        let fixed = valued(&[
            ("known.series", &[], "Count", 30.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        let (error, details) = analyze(baseline(), fixed, KNOWN_VALUE_DIFFERENCE).unwrap_err();
        assert_eq!(error, "1 known difference(s) no longer occur.");
        assert_eq!(details, vec![STALE_VALUE_DIFFERENCE]);

        // The difference changes: the entry is stale, and the new difference fails with its values.
        let changed = valued(&[
            ("known.series", &[], "Count", 30.0),
            ("value.series", &[], "Count", 17.0),
        ]);
        let (error, details) = analyze(baseline(), changed, KNOWN_VALUE_DIFFERENCE).unwrap_err();
        assert!(
            error.starts_with("1 metrics from baseline and comparison did not match."),
            "{}",
            error
        );
        assert!(error.ends_with("\n1 known difference(s) no longer occur."), "{}", error);
        assert_eq!(details.len(), 2, "{:?}", details);
        assert!(details[0].contains("comparison:  count(17)"), "{}", details[0]);
        assert_eq!(details[1], STALE_VALUE_DIFFERENCE);
    }

    /// The `metrics` section of a case that expects `lost.series` to be a count of 1 that only the baseline holds, and
    /// `extra.series` to be a count of 2 that only the comparison holds.
    const KNOWN_ONE_SIDED_SERIES: &str = "{min_series: 1, known_differences: [\
        {gap: gap/lost, issue: 3, names: [lost.series], difference: {missing: {baseline: 1}}, \
         reason: dropped by the comparison}, \
        {gap: gap/extra, issue: 4, names: [extra.series], difference: {extra: {comparison: 2}}, \
         reason: sent by the comparison only}]}";

    #[test]
    fn a_known_series_on_one_side_only_is_left_out_of_the_comparison() {
        let baseline = || valued(&[("lost.series", &[], "Count", 1.0), ("value.series", &[], "Count", 15.0)]);
        let comparison = |extra: f64| {
            valued(&[
                ("extra.series", &[], "Count", extra),
                ("value.series", &[], "Count", 15.0),
            ])
        };
        let (error, _) = analyze(baseline(), comparison(2.0), "{min_series: 1}").unwrap_err();
        assert_eq!(error, "Mismatch in metrics pairs between baseline and comparison.");
        assert_eq!(analyze(baseline(), comparison(2.0), KNOWN_ONE_SIDED_SERIES), Ok(()));

        // The value of the extra series changes: the entry is stale, and the series fails with its new value.
        let (error, details) = analyze(baseline(), comparison(3.0), KNOWN_ONE_SIDED_SERIES).unwrap_err();
        assert_eq!(
            error,
            "Mismatch in metrics pairs between baseline and comparison.\n1 known difference(s) no longer occur."
        );
        assert!(
            details.contains(&"  - extra.series (type: count, value: 3)".to_string()),
            "{:?}",
            details
        );
        assert!(
            !details.iter().any(|line| line.contains("lost.series")),
            "{:?}",
            details
        );
        assert_eq!(
            details.last().map(String::as_str),
            Some(
                "Known difference for gap/extra (#4) no longer occurs: `extra.series` in the comparison only, with the \
                 value 2 (sent by the comparison only). Update its values if the difference changed, or remove it \
                 from the case."
            )
        );
    }

    #[test]
    fn a_known_series_on_one_side_only_is_stale_when_both_sides_hold_it() {
        let options = "{min_series: 1, known_differences: [{gap: gap/lost, issue: 3, names: [lost.series], \
            difference: {missing: {baseline: 1}}, reason: dropped by the comparison}]}";
        let baseline = || valued(&[("lost.series", &[], "Count", 1.0), ("value.series", &[], "Count", 15.0)]);

        let (error, details) = analyze(baseline(), baseline(), options).unwrap_err();
        assert_eq!(error, "1 known difference(s) no longer occur.");
        assert_eq!(details.len(), 1, "{:?}", details);
        assert!(details[0].contains("gap/lost (#3)"), "{}", details[0]);

        // A comparison that holds the series with another type holds it too: the type difference still fails.
        let as_gauge = valued(&[("lost.series", &[], "Gauge", 1.0), ("value.series", &[], "Count", 15.0)]);
        let (error, details) = analyze(baseline(), as_gauge, options).unwrap_err();
        assert_eq!(
            error,
            "Mismatch in metrics pairs between baseline and comparison.\n1 known difference(s) no longer occur."
        );
        for expected in [
            "  - lost.series (type: count, value: 1)",
            "  - lost.series (type: gauge, value: 1)",
        ] {
            assert!(details.contains(&expected.to_string()), "{:?}", details);
        }
    }

    #[test]
    fn a_sketch_is_pinned_by_its_count_and_a_rate_whose_interval_differs_is_not_covered() {
        let sketch = json!({"mtype": "Sketch", "sketch": {
            "bins": [{"k": 3, "n": 2}], "count": 2, "min": 1.0, "max": 2.0, "sum": 3.0, "avg": 1.5,
        }});
        let baseline = || {
            pointed(&[
                ("rate.series", &[], json!({"mtype": "Rate", "value": 3, "interval": 10})),
                ("sketch.series", &[], sketch.clone()),
            ])
        };
        let comparison = || pointed(&[("rate.series", &[], json!({"mtype": "Rate", "value": 4, "interval": 20}))]);

        let (_, details) = analyze(baseline(), comparison(), "{min_series: 1}").unwrap_err();
        assert!(
            details.contains(&"  - sketch.series (type: sketch, count: 2)".to_string()),
            "{:?}",
            details
        );

        let options = "{min_series: 1, known_differences: [\
            {gap: gap/sketch, issue: 5, names: [sketch.series], difference: {missing: {baseline: 2}}, reason: r}, \
            {gap: gap/interval, issue: 6, names: [rate.series], difference: {value: {baseline: 3, comparison: 4}}, \
             reason: r}]}";
        let (error, details) = analyze(baseline(), comparison(), options).unwrap_err();
        assert_eq!(
            error.lines().next(),
            Some("1 metrics from baseline and comparison did not match."),
            "{}",
            error
        );
        assert!(error.ends_with("\n1 known difference(s) no longer occur."), "{}", error);
        assert!(
            details.iter().any(|line| line.contains("rate(4 over 20s)")),
            "{:?}",
            details
        );
        assert!(
            details.last().is_some_and(|line| line.contains("gap/interval (#6)")),
            "{:?}",
            details
        );
        assert!(
            !details.iter().any(|line| line.contains("sketch.series")),
            "{:?}",
            details
        );
    }

    #[test]
    fn a_value_difference_does_not_cover_a_sketch_that_both_sides_hold() {
        let sketch = |count: u64, max: f64| {
            json!({"mtype": "Sketch", "sketch": {
                "bins": [{"k": 3, "n": count}], "count": count, "min": 1.0, "max": max, "sum": 3.0, "avg": 1.5,
            }})
        };
        let options = "{min_series: 1, known_differences: [{gap: gap/sketch, issue: 5, names: [sketch.series], \
            difference: {value: {baseline: 2, comparison: 3}}, reason: r}]}";

        let (error, details) = analyze(
            pointed(&[("sketch.series", &[], sketch(2, 2.0))]),
            pointed(&[("sketch.series", &[], sketch(3, 2.0))]),
            options,
        )
        .unwrap_err();

        assert!(error.ends_with("\n1 known difference(s) no longer occur."), "{}", error);
        assert!(
            details.iter().any(|line| line.contains("sketch.series")),
            "{:?}",
            details
        );
    }

    #[test]
    fn a_known_difference_covers_one_series_of_each_name() {
        let options = "{min_series: 1, known_differences: [{gap: gap/extra, issue: 4, names: [extra.series], \
            difference: {extra: {comparison: 2}}, reason: sent by the comparison only}]}";
        let baseline = || valued(&[("value.series", &[], "Count", 15.0)]);

        // A second series of the name, with the same value, fails, though the entry matches it.
        let regressed = valued(&[
            ("extra.series", &["bound:1"], "Count", 2.0),
            ("extra.series", &["bound:2"], "Count", 2.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        let (error, details) = analyze(baseline(), regressed, options).unwrap_err();
        assert_eq!(error, "1 known difference(s) cover more than one series of a name.");
        assert_eq!(
            details,
            vec![
                "Known difference for gap/extra (#4) matches 2 series, but covers one series of each name: \
                 `extra.series` in the comparison only, with the value 2.\n  - extra.series[bound:1]\n  - \
                 extra.series[bound:2]"
            ]
        );

        // A second series of the name with another value is not covered, and fails on its own.
        let other_value = valued(&[
            ("extra.series", &["bound:1"], "Count", 2.0),
            ("extra.series", &["bound:2"], "Count", 3.0),
            ("value.series", &[], "Count", 15.0),
        ]);
        let (error, details) = analyze(baseline(), other_value, options).unwrap_err();
        assert_eq!(error, "Mismatch in metrics pairs between baseline and comparison.");
        assert!(
            details.contains(&"  - extra.series[bound:2] (type: count, value: 3)".to_string()),
            "{:?}",
            details
        );
        assert!(!details.iter().any(|line| line.contains("bound:1")), "{:?}", details);
    }

    #[test]
    fn a_metrics_known_difference_parses_only_with_an_issue_and_the_values_of_its_difference() {
        let parse = |entry: &str| {
            let options = format!("{{min_series: 1, known_differences: [{}]}}", entry);
            serde_saphyr::from_str::<MetricsOptions>(&options).map_err(|error| error.to_string())
        };

        for valid in [
            "{gap: g, issue: 1, names: [m], difference: type, reason: r}",
            "{gap: g, issue: 1, names: [m], difference: {value: {baseline: 40, comparison: 70.5}}, reason: r}",
            "{gap: g, issue: 1, names: [m], difference: {missing: {baseline: 5}}, reason: r}",
            "{gap: g, issue: 1, names: [m, n], difference: {extra: {comparison: 0}}, reason: r}",
        ] {
            let options = parse(valid).unwrap_or_else(|error| panic!("{}: {}", valid, error));
            assert_eq!(options.validate(), Ok(()), "{}", valid);
        }
        for (invalid, expected) in [
            (
                "{gap: g, names: [m], difference: type, reason: r}",
                "missing field `issue`",
            ),
            (
                "{gap: g, issue: 1, difference: type, reason: r}",
                "missing field `names`",
            ),
            (
                "{gap: g, issue: 1, names: [m], reason: r}",
                "missing field `difference`",
            ),
            (
                "{gap: g, issue: 1, names: [m], difference: tags, reason: r}",
                "unknown variant `tags`, expected one of type, value, missing, extra",
            ),
            (
                "{gap: g, issue: 1, names: [m], difference: {type: {baseline: 1}}, reason: r}",
                "unexpected value for unit enum variant",
            ),
            (
                "{gap: g, issue: 1, names: [m], difference: {value: {baseline: 40}}, reason: r}",
                "missing field `comparison`",
            ),
            (
                "{gap: g, issue: 1, names: [m], difference: {value: {baseline: count(40), comparison: 70}}, reason: r}",
                "invalid floating point",
            ),
            (
                "{gap: g, issue: 1, names: [m], difference: {missing: {comparison: 5}}, reason: r}",
                "unknown field `comparison`, expected one of baseline",
            ),
            (
                "{gap: g, issue: 1, names: [m], difference: {extra: {baseline: 5, comparison: 5}}, reason: r}",
                "unknown field `baseline`, expected one of comparison",
            ),
            (
                "{gap: g, issue: 1, names: [m], difference: type, when: {name: [m]}, reason: r}",
                "unknown field `when`",
            ),
        ] {
            let error = parse(invalid).unwrap_err();
            assert!(error.contains(expected), "{}: {}", invalid, error);
        }

        for (entry, expected) in [
            (
                "{gap: g, issue: 1, names: [], difference: type, reason: r}",
                "known difference 'g' names no series",
            ),
            (
                "{gap: g, issue: 1, names: [m], difference: {value: {baseline: 40, comparison: 40.0}}, reason: r}",
                "known difference 'g' sets the same 'baseline' and 'comparison', which is no difference",
            ),
        ] {
            assert_eq!(parse(entry).unwrap().validate(), Err(expected.to_string()), "{}", entry);
        }
    }

    #[test]
    fn an_absent_series_takes_one_name_or_prefix_outside_the_internal_names() {
        let parse = |absent: &str| {
            let options = format!("{{min_series: 1, absent: [{}]}}", absent);
            serde_saphyr::from_str::<MetricsOptions>(&options).map_err(|error| error.to_string())
        };

        let options = parse("{name: blocked.metric}, {name_prefix: dropped.}").unwrap();
        assert_eq!(
            options.absent,
            [
                AbsentSeries::Name("blocked.metric".to_string()),
                AbsentSeries::NamePrefix("dropped.".to_string())
            ]
        );
        assert_eq!(options.validate(), Ok(()));

        for invalid in ["{}", "{name: a, name_prefix: b}", "{name_prefix: ''}"] {
            let error = parse(invalid).unwrap_err();
            assert!(
                error.contains("needs one of `name` and `name_prefix`"),
                "{}: {}",
                invalid,
                error
            );
        }
        assert!(parse("{name: a, tags: [x:y]}")
            .unwrap_err()
            .contains("unknown field `tags`"));

        assert_eq!(
            parse("{name_prefix: datadog.dogstatsd.}").unwrap().validate(),
            Err(
                "'absent' names 'datadog.dogstatsd.', which the internal-name filter removes before the check: no side \
                 could hold it"
                    .to_string()
            )
        );

        let alone = serde_saphyr::from_str::<MetricsOptions>("{absent: [{name: a}]}").unwrap();
        assert_eq!(
            alone.validate(),
            Err("'metrics' sets no expectation: set 'min_series' or 'series'".to_string())
        );
    }

    #[test]
    fn context_mismatch_details_list_every_pair_in_both_directions() {
        let baseline = metrics(&[
            ("type.flip", &["env:prod"], "Count"),
            ("shared.metric", &["env:prod"], "Count"),
            ("only.in.baseline", &["env:prod"], "Count"),
        ]);
        let comparison = metrics(&[
            ("only.in.comparison", &["env:prod"], "Count"),
            ("shared.metric", &["env:prod"], "Count"),
            ("type.flip", &["env:prod"], "Gauge"),
        ]);

        let (error, details) =
            compare_metric_contexts(&baseline, &comparison).expect_err("context mismatch should be an error");

        assert_eq!(
            error.to_string(),
            "Mismatch in metrics pairs between baseline and comparison."
        );
        assert_eq!(
            details,
            vec![
                "Mismatch in metrics pairs: 2 only in baseline, 2 only in comparison.",
                "Metrics in baseline but not in comparison (2):",
                "  - only.in.baseline[env:prod] (type: count, value: 1)",
                "  - type.flip[env:prod] (type: count, value: 1)",
                "Metrics in comparison but not in baseline (2):",
                "  - only.in.comparison[env:prod] (type: count, value: 1)",
                "  - type.flip[env:prod] (type: gauge, value: 1)",
            ]
        );
    }

    #[test]
    fn matching_contexts_yield_no_mismatch() {
        let baseline = metrics(&[("shared.metric", &["env:prod"], "Count")]);
        let comparison = metrics(&[("shared.metric", &["env:prod"], "Count")]);

        assert!(compare_metric_contexts(&baseline, &comparison).is_ok());
    }
}
