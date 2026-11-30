use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroUsize;

use saluki_error::{generic_error, ErrorContext as _, GenericError};
use serde::Deserialize;
use serde_json::{json, Value};
use stele::{Metric, MetricValue};
use tracing::{error, info, warn};

use super::expectations::MetricsExpectations;
use super::join_failures;
use super::ratchet::{DiffKind, FieldDiff, KnownDifference, Ratchet};
use crate::steps::intake::metrics::{
    get_formatted_metric_value, MetricType, NormalizedMetric, NormalizedMetricContext, NormalizedMetrics,
};
use crate::steps::intake::{CollectedData, MetricCriteria};

/// A metric context and type pair, used for comparing metrics between different sets.
type ContextTypePair<'a> = (&'a NormalizedMetricContext, MetricType);

/// The path of a series whose type differs between the sides.
const TYPE_PATH: &str = "type";

/// The path of a series whose value differs between the sides.
const VALUE_PATH: &str = "value";

/// The path of a series that only one side holds.
const SERIES_PATH: &str = "series";

/// The field of the view of a series that a metrics known difference must scope its entry to.
const NAME_FIELD: &str = "name";

/// Options for metrics analysis, set in the `metrics` section of a `compare` step.
///
/// The expectations (`min_series` and `series`) say what each side must hold. The step checks them before it compares
/// the sides, and a known difference never excuses an unmet expectation.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsOptions {
    /// The minimum number of series that each side is expected to hold after the internal-name filter.
    pub min_series: Option<NonZeroUsize>,

    /// Criteria that one series of each side must meet, one entry for each.
    pub series: Vec<MetricCriteria>,

    /// Differences between the series of the sides that are expected, each tagged with the gap and the issue that
    /// explain it.
    ///
    /// A covered series is left out of the comparison. An entry that matches nothing fails the analysis, so that fixing
    /// a gap requires removing its entries.
    pub known_differences: Vec<KnownDifference>,
}

impl MetricsOptions {
    /// Checks that the section sets an expectation, and that each known difference names an issue and covers one path
    /// of named series, with the kinds and the pinned values that the path takes.
    ///
    /// # Errors
    ///
    /// If the section sets no expectation, or if a known difference names no issue, has a path, a kind or a pinned
    /// value that a metrics known difference does not take, or is not scoped to series names with
    /// `when: {name: [...]}`, an error is returned.
    pub fn validate(&self) -> Result<(), String> {
        if self.min_series.is_none() && self.series.is_empty() {
            return Err("'metrics' sets no expectation: set 'min_series' or 'series'".to_string());
        }
        self.known_differences.iter().try_for_each(validate_known_difference)
    }

    /// Returns what each side must hold.
    pub fn expectations(&self) -> MetricsExpectations {
        MetricsExpectations {
            min_series: self.min_series,
            series: self.series.clone(),
        }
    }
}

/// Checks that a metrics known difference names an issue and covers one path of named series, with the kinds and the
/// pinned values that the path takes.
fn validate_known_difference(entry: &KnownDifference) -> Result<(), String> {
    if entry.issue.is_none() {
        return Err(format!("known difference '{}' names no 'issue'", entry.gap));
    }
    let path = match entry.paths.as_slice() {
        [path] if [TYPE_PATH, VALUE_PATH, SERIES_PATH].contains(&path.as_str()) => path.as_str(),
        _ => {
            return Err(format!(
                "known difference '{}' has the paths [{}]: a metrics known difference has exactly one path, '{}', \
                 '{}' or '{}'",
                entry.gap,
                entry.paths.join(", "),
                TYPE_PATH,
                VALUE_PATH,
                SERIES_PATH
            ))
        }
    };
    // For each side, `None` when the entry must pin the value of the series on that side, or why it can't.
    let (baseline_rule, comparison_rule) = if path == SERIES_PATH {
        match entry.kinds.as_slice() {
            [DiffKind::Missing] => (None, Some("only the baseline holds the series")),
            [DiffKind::Extra] => (Some("only the comparison holds the series"), None),
            _ => {
                return Err(format!(
                    "known difference '{}' covers a series on one side only, so it must set `kinds` to `[missing]` or \
                     `[extra]`",
                    entry.gap
                ))
            }
        }
    } else if entry.kinds.iter().any(|kind| *kind != DiffKind::Value) {
        return Err(format!(
            "known difference '{}' has a kind other than 'value': a difference at '{}' is always a 'value' difference",
            entry.gap, path
        ));
    } else if path == VALUE_PATH {
        (None, None)
    } else {
        let unpinned = Some("a type difference pins no value");
        (unpinned, unpinned)
    };
    if entry.when.keys().ne([NAME_FIELD]) {
        return Err(format!(
            "known difference '{}' must name its series with `when: {{{}: [...]}}`, and nothing else",
            entry.gap, NAME_FIELD
        ));
    }
    for (side, pin, rule) in [
        ("baseline", &entry.baseline, baseline_rule),
        ("comparison", &entry.comparison, comparison_rule),
    ] {
        match (pin, rule) {
            (None, None) => {
                return Err(format!(
                    "known difference '{}' covers '{}', so it must set '{}' to the value of the series on that side",
                    entry.gap, path, side
                ))
            }
            (Some(_), Some(unpinned)) => {
                return Err(format!(
                    "known difference '{}' sets '{}', but {}",
                    entry.gap, side, unpinned
                ))
            }
            (Some(pin), None) if pin.as_f64().is_none() => {
                return Err(format!(
                    "known difference '{}' sets '{}' to {}, which is not a number",
                    entry.gap, side, pin
                ))
            }
            _ => {}
        }
    }
    if path == VALUE_PATH
        && entry.baseline.as_ref().and_then(Value::as_f64) == entry.comparison.as_ref().and_then(Value::as_f64)
    {
        return Err(format!(
            "known difference '{}' sets the same 'baseline' and 'comparison', which is no difference",
            entry.gap
        ));
    }
    Ok(())
}

/// Analyzes metrics for correctness.
pub struct MetricsAnalyzer {
    baseline_metrics: NormalizedMetrics,
    comparison_metrics: NormalizedMetrics,
    options: Option<MetricsOptions>,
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

        Ok(Self {
            baseline_metrics,
            comparison_metrics,
            options,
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
        let mut ratchet = Ratchet::new(&known_differences);
        remove_known_type_differences(&mut baseline_metrics, &mut comparison_metrics, &mut ratchet);
        remove_known_one_sided_series(&mut baseline_metrics, &mut comparison_metrics, &mut ratchet);
        remove_known_value_differences(&mut baseline_metrics, &mut comparison_metrics, &mut ratchet);

        // Every difference is reported: an unmet expectation, or a series on one side only, does not stop the
        // comparison of the values of the series that both sides hold. A known difference that matched nothing is
        // stale: its gap is fixed, the difference changed, or the entry is wrong.
        join_failures([
            unmet,
            compare_metric_contexts(&baseline_metrics, &comparison_metrics).err(),
            compare_metric_values(&baseline_metrics, &comparison_metrics).err(),
            stale_failure(ratchet.stale_entries()),
        ])
    }
}

/// Removes from both sides each series whose type differs between them, when a known difference covers it.
///
/// A series has a type difference when each side holds its context with exactly one type, and the two differ. A side
/// that holds the context with another type as well has an unexpected series, which stays and fails the comparison.
/// The difference is at `type`, of kind `value`, and the view that an entry's `when` matches holds the series `name`.
fn remove_known_type_differences(
    baseline_metrics: &mut NormalizedMetrics, comparison_metrics: &mut NormalizedMetrics, ratchet: &mut Ratchet<'_>,
) {
    let (baseline_only, comparison_only) = context_differences(baseline_metrics, comparison_metrics);
    let is_single_type = |metrics: &NormalizedMetrics, context: &NormalizedMetricContext| {
        metrics
            .metrics()
            .iter()
            .filter(|metric| metric.context() == context)
            .map(|metric| metric.value_type())
            .collect::<HashSet<_>>()
            .len()
            == 1
    };
    let mut known = HashSet::new();
    for baseline_metric in &baseline_only {
        let context = baseline_metric.context();
        if !is_single_type(baseline_metrics, context) || !is_single_type(comparison_metrics, context) {
            continue;
        }
        for comparison_metric in comparison_only.iter().filter(|other| other.context() == context) {
            let (baseline_type, comparison_type) = (baseline_metric.value_type(), comparison_metric.value_type());
            let diff = FieldDiff {
                path: TYPE_PATH.to_string(),
                kind: DiffKind::Value,
                baseline: Some(Value::String(baseline_type.to_string())),
                comparison: Some(Value::String(comparison_type.to_string())),
            };
            if ratchet.allows(&diff, &name_view(context)) {
                info!(
                    "Known difference: '{}' is a {} in the baseline and a {} in the comparison.",
                    context, baseline_type, comparison_type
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
/// A series is on one side only when the other side holds no series of its context, of any type. The difference is at
/// `series`, of kind `missing` for a series that only the baseline holds and `extra` for one that only the comparison
/// holds, with the value of the series on the side that holds it. The view that an entry's `when` matches holds the
/// series `name`.
fn remove_known_one_sided_series(
    baseline_metrics: &mut NormalizedMetrics, comparison_metrics: &mut NormalizedMetrics, ratchet: &mut Ratchet<'_>,
) {
    let known_in_baseline = known_one_sided_series(baseline_metrics, comparison_metrics, DiffKind::Missing, ratchet);
    let known_in_comparison = known_one_sided_series(comparison_metrics, baseline_metrics, DiffKind::Extra, ratchet);

    baseline_metrics
        .remove_matching(|metric| known_in_baseline.contains(&(metric.context().clone(), metric.value_type())));
    comparison_metrics
        .remove_matching(|metric| known_in_comparison.contains(&(metric.context().clone(), metric.value_type())));
}

/// Returns the series of `side` whose context `other` does not hold, that a known difference of `kind` covers.
fn known_one_sided_series(
    side: &NormalizedMetrics, other: &NormalizedMetrics, kind: DiffKind, ratchet: &mut Ratchet<'_>,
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
        let Some(value) = pinned_value(metric.normalized_value()) else {
            continue;
        };
        let (baseline, comparison) = match kind {
            DiffKind::Missing => (Some(json!(value)), None),
            _ => (None, Some(json!(value))),
        };
        let diff = FieldDiff {
            path: SERIES_PATH.to_string(),
            kind,
            baseline,
            comparison,
        };
        if ratchet.allows(&diff, &name_view(metric.context())) {
            info!(
                "Known difference: '{}' is a {} of {} in the {} only.",
                metric.context(),
                metric.value_type(),
                value,
                if kind == DiffKind::Missing {
                    "baseline"
                } else {
                    "comparison"
                }
            );
            known.insert((metric.context().clone(), metric.value_type()));
        }
    }
    known
}

/// Removes from both sides each series whose value differs between them, when a known difference covers it.
///
/// A series has a value difference when both sides hold its context with the same type, and the values differ. The
/// difference is at `value`, of kind `value`, with the value of the series on each side. A rate whose interval differs
/// has no value difference that an entry can cover. The view that an entry's `when` matches holds the series `name`.
fn remove_known_value_differences(
    baseline_metrics: &mut NormalizedMetrics, comparison_metrics: &mut NormalizedMetrics, ratchet: &mut Ratchet<'_>,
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
        if let (MetricValue::Rate { interval: a, .. }, MetricValue::Rate { interval: b, .. }) =
            (baseline_value, comparison_value)
        {
            if a != b {
                continue;
            }
        }
        let (Some(baseline), Some(comparison)) = (pinned_value(baseline_value), pinned_value(comparison_value)) else {
            continue;
        };
        let diff = FieldDiff {
            path: VALUE_PATH.to_string(),
            kind: DiffKind::Value,
            baseline: Some(json!(baseline)),
            comparison: Some(json!(comparison)),
        };
        if ratchet.allows(&diff, &name_view(baseline_metric.context())) {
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

/// Returns the view of a series that the `when` of a metrics known difference matches: its name.
fn name_view(context: &NormalizedMetricContext) -> BTreeMap<String, Value> {
    BTreeMap::from([(NAME_FIELD.to_string(), json!(context.name()))])
}

/// Returns the value of a series as a known difference pins it: a number, read at its own interval for a rate.
///
/// A sketch has no single value, so no known difference covers its value, or a sketch on one side only.
fn pinned_value(value: &MetricValue) -> Option<f64> {
    match value {
        MetricValue::Count { value } | MetricValue::Gauge { value } | MetricValue::Rate { value, .. } => Some(*value),
        MetricValue::Sketch { .. } => None,
    }
}

/// Returns a failure that lists the `stale` known differences, if there are any.
fn stale_failure(stale: Vec<String>) -> Option<(GenericError, Vec<String>)> {
    if stale.is_empty() {
        return None;
    }
    for line in &stale {
        error!("{}", line);
    }
    Some((
        generic_error!("{} known difference path(s) no longer occur.", stale.len()),
        stale,
    ))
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
/// value, unless it is a sketch.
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

    let describe = |metric: &NormalizedMetric| match pinned_value(metric.normalized_value()) {
        Some(value) => format!(
            "  - {} (type: {}, value: {})",
            metric.context(),
            metric.value_type(),
            value
        ),
        None => format!("  - {} (type: {})", metric.context(), metric.value_type()),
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

        if baseline_value != comparison_value {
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

            let detail = format!(
                "  {}\n    baseline:    {}\n    comparison:  {}",
                baseline_metric.context(),
                get_formatted_metric_values(baseline_metric, baseline_value),
                get_formatted_metric_values(comparison_metric, comparison_value),
            );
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
    let name = metric.context().name();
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

    use super::{compare_metric_contexts, MetricsAnalyzer, MetricsOptions};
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
        paths: [type], when: {name: [known.series]}, reason: a gauge in the comparison}]}";

    fn analyze(
        baseline: NormalizedMetrics, comparison: NormalizedMetrics, options: &str,
    ) -> Result<(), (String, Vec<String>)> {
        let options = serde_saphyr::from_str::<MetricsOptions>(options).expect("options should parse");
        options.validate().expect("options should be valid");
        MetricsAnalyzer {
            baseline_metrics: baseline,
            comparison_metrics: comparison,
            options: Some(options),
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
        assert_eq!(error, "1 known difference path(s) no longer occur.");
        assert!(details[0].contains("gap/as-gauge (#1)"), "{:?}", details);

        // A series that one side lost is not a type difference: the entry is stale, and the loss still fails.
        let lost = valued(&[("value.series", &[], "Count", 15.0)]);
        let (error, details) = analyze(baseline(), lost, KNOWN_TYPE_DIFFERENCE).unwrap_err();
        assert_eq!(
            error,
            "Mismatch in metrics pairs between baseline and comparison.\n1 known difference path(s) no longer occur."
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
        let options = "{min_series: 1, known_differences: [{gap: gap/as-gauge, issue: 1, paths: [type], \
            when: {name: [known.series, value.series]}, reason: a gauge in the comparison}]}";
        let comparison = valued(&[
            ("known.series", &[], "Gauge", 3.0),
            ("value.series", &[], "Count", 15.0),
        ]);

        let (error, details) = analyze(baseline(), comparison, options).unwrap_err();
        assert_eq!(error, "1 known difference path(s) no longer occur.");
        assert_eq!(details.len(), 1, "{:?}", details);
        assert!(
            details[0].contains("path `type` when `name` is \"value.series\""),
            "{}",
            details[0]
        );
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
        paths: [value], when: {name: [value.series]}, baseline: 15, comparison: 16, reason: the comparison counts one more}]}";

    /// The stale line of `KNOWN_VALUE_DIFFERENCE`.
    const STALE_VALUE_DIFFERENCE: &str = "Known difference for gap/count-differs (#2) no longer occurs: path `value` \
        when `name` is \"value.series\", with baseline 15 and comparison 16 (the comparison counts one more). Update its values \
        if the difference changed, or remove it from the case.";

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
        assert_eq!(error, "1 known difference path(s) no longer occur.");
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
        assert!(
            error.ends_with("\n1 known difference path(s) no longer occur."),
            "{}",
            error
        );
        assert_eq!(details.len(), 2, "{:?}", details);
        assert!(details[0].contains("comparison:  count(17)"), "{}", details[0]);
        assert_eq!(details[1], STALE_VALUE_DIFFERENCE);
    }

    /// The `metrics` section of a case that expects `lost.series` to be a count of 1 that only the baseline holds, and
    /// `extra.series` to be a count of 2 that only the comparison holds.
    const KNOWN_ONE_SIDED_SERIES: &str = "{min_series: 1, known_differences: [\
        {gap: gap/lost, issue: 3, paths: [series], kinds: [missing], when: {name: [lost.series]}, baseline: 1, \
         reason: dropped by the comparison}, \
        {gap: gap/extra, issue: 4, paths: [series], kinds: [extra], when: {name: [extra.series]}, comparison: 2, \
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
            "Mismatch in metrics pairs between baseline and comparison.\n1 known difference path(s) no longer occur."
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
                "Known difference for gap/extra (#4) no longer occurs: path `series` when `name` is \"extra.series\", \
                 with comparison 2 (sent by the comparison only). Update its values if the difference changed, or \
                 remove it from the case."
            )
        );
    }

    #[test]
    fn a_known_series_on_one_side_only_is_stale_when_both_sides_hold_it() {
        let options =
            "{min_series: 1, known_differences: [{gap: gap/lost, issue: 3, paths: [series], kinds: [missing], \
            when: {name: [lost.series]}, baseline: 1, reason: dropped by the comparison}]}";
        let baseline = || valued(&[("lost.series", &[], "Count", 1.0), ("value.series", &[], "Count", 15.0)]);

        let (error, details) = analyze(baseline(), baseline(), options).unwrap_err();
        assert_eq!(error, "1 known difference path(s) no longer occur.");
        assert_eq!(details.len(), 1, "{:?}", details);
        assert!(details[0].contains("gap/lost (#3)"), "{}", details[0]);

        // A comparison that holds the series with another type holds it too: the type difference still fails.
        let as_gauge = valued(&[("lost.series", &[], "Gauge", 1.0), ("value.series", &[], "Count", 15.0)]);
        let (error, details) = analyze(baseline(), as_gauge, options).unwrap_err();
        assert_eq!(
            error,
            "Mismatch in metrics pairs between baseline and comparison.\n1 known difference path(s) no longer occur."
        );
        for expected in [
            "  - lost.series (type: count, value: 1)",
            "  - lost.series (type: gauge, value: 1)",
        ] {
            assert!(details.contains(&expected.to_string()), "{:?}", details);
        }
    }

    #[test]
    fn no_known_difference_covers_a_sketch_or_a_rate_whose_interval_differs() {
        let sketch = json!({"mtype": "Sketch", "sketch": {
            "bins": [{"k": 3, "n": 2}], "count": 2, "min": 1.0, "max": 2.0, "sum": 3.0, "avg": 1.5,
        }});
        let options = "{min_series: 1, known_differences: [\
            {gap: gap/sketch, issue: 5, paths: [series], kinds: [missing], when: {name: [sketch.series]}, baseline: 2, \
             reason: r}, \
            {gap: gap/interval, issue: 6, paths: [value], when: {name: [rate.series]}, baseline: 3, comparison: 4, \
             reason: r}]}";
        let baseline = pointed(&[
            ("rate.series", &[], json!({"mtype": "Rate", "value": 3, "interval": 10})),
            ("sketch.series", &[], sketch),
        ]);
        let comparison = pointed(&[("rate.series", &[], json!({"mtype": "Rate", "value": 4, "interval": 20}))]);

        let (error, details) = analyze(baseline, comparison, options).unwrap_err();
        assert!(
            error.starts_with(
                "Mismatch in metrics pairs between baseline and comparison.\n1 metrics from baseline and comparison \
                 did not match."
            ),
            "{}",
            error
        );
        assert!(
            error.ends_with("\n2 known difference path(s) no longer occur."),
            "{}",
            error
        );
        assert!(
            details.contains(&"  - sketch.series (type: sketch)".to_string()),
            "{:?}",
            details
        );
        assert!(
            details.iter().any(|line| line.contains("rate(4 over 20s)")),
            "{:?}",
            details
        );
    }

    #[test]
    fn metrics_known_differences_name_an_issue_and_a_series() {
        let validate = |entry: &str| {
            let options = format!("{{min_series: 1, known_differences: [{}]}}", entry);
            serde_saphyr::from_str::<MetricsOptions>(&options)
                .expect("options should parse")
                .validate()
        };

        for valid in [
            "{gap: g, issue: 1, paths: [type], when: {name: [m]}, reason: r}",
            "{gap: g, issue: 1, paths: [type], kinds: [value], when: {name: [m]}, reason: r}",
            "{gap: g, issue: 1, paths: [value], when: {name: [m]}, baseline: 40, comparison: 70.5, reason: r}",
            "{gap: g, issue: 1, paths: [value], kinds: [value], when: {name: [m]}, baseline: 0, comparison: -1, \
             reason: r}",
            "{gap: g, issue: 1, paths: [series], kinds: [missing], when: {name: [m]}, baseline: 5, reason: r}",
            "{gap: g, issue: 1, paths: [series], kinds: [extra], when: {name: [m, n]}, comparison: 0, reason: r}",
        ] {
            assert_eq!(validate(valid), Ok(()), "{}", valid);
        }
        let cases = [
            (
                "{gap: g, paths: [type], when: {name: [m]}, reason: r}",
                "names no 'issue'",
            ),
            (
                "{gap: g, issue: 1, paths: [tags], when: {name: [m]}, reason: r}",
                "has the paths [tags]: a metrics known difference has exactly one path, 'type', 'value' or 'series'",
            ),
            (
                "{gap: g, issue: 1, paths: [type, value], when: {name: [m]}, baseline: 1, comparison: 2, reason: r}",
                "has the paths [type, value]",
            ),
            (
                "{gap: g, issue: 1, paths: [type], kinds: [missing], when: {name: [m]}, reason: r}",
                "a kind other than 'value': a difference at 'type'",
            ),
            (
                "{gap: g, issue: 1, paths: [value], kinds: [extra], when: {name: [m]}, baseline: 1, comparison: 2, \
                 reason: r}",
                "a kind other than 'value': a difference at 'value'",
            ),
            ("{gap: g, issue: 1, paths: [type], reason: r}", "when: {name: [...]}"),
            (
                "{gap: g, issue: 1, paths: [type], when: {name: [m], tags: [t]}, reason: r}",
                "when: {name: [...]}",
            ),
            (
                "{gap: g, issue: 1, paths: [type], when: {name: [m]}, baseline: count, reason: r}",
                "sets 'baseline', but a type difference pins no value",
            ),
            (
                "{gap: g, issue: 1, paths: [value], when: {name: [m]}, baseline: 40, reason: r}",
                "covers 'value', so it must set 'comparison' to the value of the series on that side",
            ),
            (
                "{gap: g, issue: 1, paths: [value], when: {name: [m]}, comparison: 70, reason: r}",
                "covers 'value', so it must set 'baseline'",
            ),
            (
                "{gap: g, issue: 1, paths: [value], when: {name: [m]}, baseline: count(40), comparison: 70, reason: r}",
                "sets 'baseline' to \"count(40)\", which is not a number",
            ),
            (
                "{gap: g, issue: 1, paths: [value], when: {name: [m]}, baseline: 40, comparison: 40.0, reason: r}",
                "sets the same 'baseline' and 'comparison', which is no difference",
            ),
            (
                "{gap: g, issue: 1, paths: [series], when: {name: [m]}, baseline: 5, reason: r}",
                "must set `kinds` to `[missing]` or `[extra]`",
            ),
            (
                "{gap: g, issue: 1, paths: [series], kinds: [missing, extra], when: {name: [m]}, baseline: 5, \
                 reason: r}",
                "must set `kinds` to `[missing]` or `[extra]`",
            ),
            (
                "{gap: g, issue: 1, paths: [series], kinds: [missing], when: {name: [m]}, reason: r}",
                "covers 'series', so it must set 'baseline'",
            ),
            (
                "{gap: g, issue: 1, paths: [series], kinds: [missing], when: {name: [m]}, baseline: 5, comparison: 5, \
                 reason: r}",
                "sets 'comparison', but only the baseline holds the series",
            ),
            (
                "{gap: g, issue: 1, paths: [series], kinds: [extra], when: {name: [m]}, baseline: 5, comparison: 5, \
                 reason: r}",
                "sets 'baseline', but only the comparison holds the series",
            ),
        ];
        for (entry, expected) in cases {
            let error = validate(entry).unwrap_err();
            assert!(error.contains(expected), "{}: {}", entry, error);
        }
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
