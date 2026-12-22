//! What a metric must look like to count as received by an intake.

use serde::Deserialize;
use stele::MetricValue;

use super::metrics::{get_formatted_metric_value, MetricType, NormalizedMetric, NormalizedMetrics};
use crate::core::template::Template;

/// How the expected tags of a [`MetricCriteria`] must relate to an observed context's normalized tags.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TagMatch {
    /// Every expected tag is present; extra tags are allowed.
    #[default]
    Subset,
    /// The context's tag set equals the expected set after sorting and deduplication.
    Exact,
}

/// The first criterion an observed context with the expected name fails.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mismatch {
    Tags,
    Type,
    /// The context does not hold exactly the expected points.
    Points,
    Value,
    /// The context meets every other criterion, but holds a tag with an absent key.
    AbsentTagKeys,
}

/// Name prefixes of the series that the Agent's kubelet and containerd checks emit. These checks tag the containers
/// that they read, so a series of them can hold the tags that a criterion without a name looks for. Such a criterion
/// ignores them, so that a check cannot meet it in place of the tags that it is meant to check.
const AGENT_CHECK_PREFIXES: [&str; 2] = ["kubernetes.", "containerd."];

/// The number of observed points that a points mismatch lists.
const MAX_LISTED_POINTS: usize = 5;

/// A point that a context must hold: a timestamp in seconds since the Unix epoch, a value and, for a rate, optionally
/// its interval in seconds.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExpectedPoint {
    timestamp: u64,
    value: f64,
    #[serde(default)]
    interval: Option<u64>,
}

impl ExpectedPoint {
    /// Creates a point with `timestamp` and `value`, and for a rate, optionally `interval`.
    #[cfg(test)]
    pub fn new(timestamp: u64, value: f64, interval: Option<u64>) -> Self {
        Self {
            timestamp,
            value,
            interval,
        }
    }

    /// Returns whether the observed point `(timestamp, value)` is this point. The value must be exactly equal, without
    /// the tolerance of [`value_matches`], so that a value that a side changes slightly fails.
    fn matches(&self, timestamp: u64, value: &MetricValue) -> bool {
        if timestamp != self.timestamp {
            return false;
        }
        match value {
            MetricValue::Count { value } | MetricValue::Gauge { value } => {
                self.interval.is_none() && *value == self.value
            }
            MetricValue::Rate { interval, value } => {
                self.interval.is_none_or(|expected| expected == *interval) && *value == self.value
            }
            MetricValue::Sketch { .. } => false,
        }
    }

    fn describe(&self) -> String {
        match self.interval {
            Some(interval) => format!("({} => {} over {}s)", self.timestamp, self.value, interval),
            None => format!("({} => {})", self.timestamp, self.value),
        }
    }
}

/// A name, tags, and optionally a type, the exact points or a value, that one normalized metric context must meet by
/// itself.
///
/// Contexts are never combined: a criterion met by one context and another met by a second do not add up. Criteria
/// without a name are met by a context of any name, so they must name at least one tag.
///
/// With points, the raw points of the context must be exactly the expected points, whatever their order and the requests
/// that carried them. A missing, extra or duplicate point fails, and so does a wrong timestamp, value or interval. Raw
/// points are not normalized, so two gauge points with one timestamp both count.
///
/// Absent tag keys apply to every context that meets the other criteria, not to one: one such context without the key
/// shows nothing when another one holds it.
#[derive(Clone, Debug)]
pub struct MetricCriteria {
    name: Option<String>,
    /// Expected tags, sorted and deduplicated like those of an observed context.
    tags: Vec<String>,
    tags_match: TagMatch,
    metric_type: Option<MetricType>,
    /// The exact raw points of the context, or empty if the criteria don't check the points.
    points: Vec<ExpectedPoint>,
    value: Option<f64>,
    /// Tag keys that no context that meets the other criteria may hold, sorted and deduplicated.
    absent_tag_keys: Vec<String>,
}

/// [`MetricCriteria`] as a case writes them, as a map of `name`, `tags`, `tags_match`, `metric_type`, `points`, `value`
/// and `absent_tag_keys`.
///
/// A tag may hold references to the endpoint or the identity of a participant, which the step fills in when it runs.
/// Until then, `criteria` holds the tags as written.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "CriteriaFields")]
pub struct WrittenCriteria {
    pub(crate) criteria: MetricCriteria,
    tags: Vec<Template>,
}

/// The fields of [`WrittenCriteria`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CriteriaFields {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tags: Vec<Template>,
    #[serde(default)]
    tags_match: TagMatch,
    #[serde(default)]
    metric_type: Option<MetricType>,
    #[serde(default)]
    points: Vec<ExpectedPoint>,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    absent_tag_keys: Vec<String>,
}

impl TryFrom<CriteriaFields> for WrittenCriteria {
    type Error = String;

    fn try_from(fields: CriteriaFields) -> Result<Self, Self::Error> {
        let criteria = MetricCriteria::new(
            fields.name,
            fields.tags.iter().map(|tag| tag.text().to_string()).collect(),
            fields.tags_match,
            fields.metric_type,
            fields.value,
            fields.absent_tag_keys,
        )?
        .with_points(fields.points)?;
        Ok(Self {
            criteria,
            tags: fields.tags,
        })
    }
}

impl WrittenCriteria {
    /// Fills in the references of the tags with `fill`.
    ///
    /// # Errors
    ///
    /// If `fill` fails for a tag, its error is returned.
    pub fn fill<E>(&mut self, fill: impl FnMut(&Template) -> Result<String, E>) -> Result<(), E> {
        let tags = self.tags.iter().map(fill).collect::<Result<_, _>>()?;
        self.criteria = self.criteria.with_tags(tags);
        Ok(())
    }
}

impl MetricCriteria {
    /// Creates the criteria. Expected tags and absent tag keys are sorted and deduplicated.
    ///
    /// # Errors
    ///
    /// An error is returned if `value` is combined with a sketch `metric_type`, which no observed metric can match, if
    /// criteria without a name hold no tags, which any context would meet, or if an absent tag key is empty, holds a
    /// colon, or is the key of an expected tag.
    pub fn new(
        name: Option<String>, mut tags: Vec<String>, tags_match: TagMatch, metric_type: Option<MetricType>,
        value: Option<f64>, mut absent_tag_keys: Vec<String>,
    ) -> Result<Self, String> {
        if value.is_some() && metric_type == Some(MetricType::Sketch) {
            let label = name
                .as_deref()
                .map_or("a criterion without a name".to_string(), |name| format!("`{}`", name));
            return Err(format!(
                "{} can't combine `value` with `metric_type: sketch`: a sketch has no single value to compare",
                label
            ));
        }
        if name.is_none() && tags.is_empty() {
            return Err("a criterion without a `name` needs `tags`: any metric would meet it".to_string());
        }
        for key in &absent_tag_keys {
            if key.is_empty() || key.contains(':') {
                return Err(format!(
                    "`absent_tag_keys` holds `{}`: write a tag key alone, such as `pod`",
                    key
                ));
            }
            if let Some(tag) = tags.iter().find(|tag| tag_key(tag) == key) {
                return Err(format!(
                    "`absent_tag_keys` holds `{}`, but `tags` expects `{}`: no metric can meet both",
                    key, tag
                ));
            }
        }

        tags.sort_unstable();
        tags.dedup();
        absent_tag_keys.sort_unstable();
        absent_tag_keys.dedup();
        Ok(Self {
            name,
            tags,
            tags_match,
            metric_type,
            points: Vec::new(),
            value,
            absent_tag_keys,
        })
    }

    /// These criteria with `points` as the exact raw points that a context must hold.
    ///
    /// # Errors
    ///
    /// An error is returned if `points` is combined with `value`, which would apply a second rule to the same points, or
    /// with a sketch `metric_type`, whose points have no single value, or if a point sets `interval` and `metric_type`
    /// is not `rate`.
    pub fn with_points(self, points: Vec<ExpectedPoint>) -> Result<Self, String> {
        if !points.is_empty() {
            let label = self
                .name
                .as_deref()
                .map_or("a criterion without a name".to_string(), |name| format!("`{}`", name));
            if self.value.is_some() {
                return Err(format!(
                    "{} can't combine `points` with `value`: give each point its value",
                    label
                ));
            }
            if self.metric_type == Some(MetricType::Sketch) {
                return Err(format!(
                    "{} can't combine `points` with `metric_type: sketch`: a sketch point has no single value",
                    label
                ));
            }
            if points.iter().any(|point| point.interval.is_some()) && self.metric_type != Some(MetricType::Rate) {
                return Err(format!(
                    "{} sets the `interval` of a point, which needs `metric_type: rate`",
                    label
                ));
            }
        }
        Ok(Self { points, ..self })
    }

    /// The expected name, or `None` if a context of any name can meet the criteria.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The expected tags, sorted and deduplicated.
    pub fn tags(&self) -> &[String] {
        &self.tags
    }

    /// These criteria with `name` as the expected name, or with no name if it is `None`. Unlike
    /// [`MetricCriteria::new`], it allows criteria with no name and no tags, for a step that selects the metrics itself.
    pub fn with_name(&self, name: Option<&str>) -> Self {
        Self {
            name: name.map(str::to_string),
            ..self.clone()
        }
    }

    /// These criteria with `tags` as the expected tags, normalized like those of [`MetricCriteria::new`].
    pub fn with_tags(&self, mut tags: Vec<String>) -> Self {
        tags.sort_unstable();
        tags.dedup();
        Self { tags, ..self.clone() }
    }

    /// Returns whether one context in `metrics` meets every criterion, and no context that meets the others holds an
    /// absent tag key. Only contexts with the expected name count, if the criteria set one.
    pub fn is_met_by(&self, metrics: &NormalizedMetrics) -> bool {
        let mut met = false;
        for metric in self.candidates(metrics) {
            match self.mismatch(metric) {
                None => met = true,
                Some(Mismatch::AbsentTagKeys) => return false,
                Some(_) => {}
            }
        }
        met
    }

    /// Returns the contexts in `metrics` that meet every criterion but the absent tag keys, and hold one of these keys.
    pub fn holding_absent_keys<'a>(&self, metrics: &'a NormalizedMetrics) -> Vec<&'a NormalizedMetric> {
        self.candidates(metrics)
            .filter(|metric| self.mismatch(metric) == Some(Mismatch::AbsentTagKeys))
            .collect()
    }

    /// Returns the contexts in `metrics` that can meet the criteria: those with the expected name, if the criteria set
    /// one, or else those that are not series of an Agent check.
    pub fn candidates<'a>(&self, metrics: &'a NormalizedMetrics) -> impl Iterator<Item = &'a NormalizedMetric> {
        let name = self.name.clone();
        metrics.metrics().iter().filter(move |metric| {
            let metric_name = metric.context().name();
            match &name {
                Some(name) => metric_name == name.as_str(),
                None => !AGENT_CHECK_PREFIXES
                    .iter()
                    .any(|prefix| metric_name.starts_with(prefix)),
            }
        })
    }

    /// Returns the first criterion `metric` fails, checking tags, then type, then points, then value, then absent tag
    /// keys. The name isn't checked.
    pub fn mismatch(&self, metric: &NormalizedMetric) -> Option<Mismatch> {
        let observed_tags = metric.context().tags();
        let tags_hold = match self.tags_match {
            TagMatch::Subset => self.tags.iter().all(|tag| observed_tags.contains(tag)),
            TagMatch::Exact => self.tags == observed_tags,
        };
        if !tags_hold {
            return Some(Mismatch::Tags);
        }

        if self.metric_type.is_some_and(|expected| expected != metric.value_type()) {
            return Some(Mismatch::Type);
        }

        if !self.points.is_empty() && !self.holds_exactly_the_points(metric.raw_values()) {
            return Some(Mismatch::Points);
        }
        if let Some(expected) = self.value {
            if !value_matches(metric.normalized_value(), expected) {
                return Some(Mismatch::Value);
            }
        }

        if self.absent_tags(metric).next().is_some() {
            return Some(Mismatch::AbsentTagKeys);
        }

        None
    }

    /// Returns whether `observed` holds exactly the expected points, in any order.
    fn holds_exactly_the_points(&self, observed: &[(u64, MetricValue)]) -> bool {
        if observed.len() != self.points.len() {
            return false;
        }
        // A point matches only points with an exactly equal timestamp and value. A rate point without an interval
        // matches a rate point of any interval, but normalization rejects a context whose rate points have different
        // intervals. So the points that an expected point can match are all equal, and taking the first free match
        // never blocks a later one.
        let mut taken = vec![false; observed.len()];
        self.points.iter().all(|expected| {
            let found = observed
                .iter()
                .enumerate()
                .position(|(index, (timestamp, value))| !taken[index] && expected.matches(*timestamp, value));
            found.map(|index| taken[index] = true).is_some()
        })
    }

    /// Returns the tags of `metric` whose key is an absent tag key.
    fn absent_tags<'a>(&'a self, metric: &'a NormalizedMetric) -> impl Iterator<Item = &'a String> {
        metric
            .context()
            .tags()
            .iter()
            .filter(|tag| self.absent_tag_keys.iter().any(|key| key == tag_key(tag)))
    }

    /// Explains how `metric` fails `mismatch`.
    pub fn describe_mismatch(&self, mismatch: Mismatch, metric: &NormalizedMetric) -> String {
        match mismatch {
            Mismatch::Tags => {
                let observed_tags = metric.context().tags();
                let missing = self
                    .tags
                    .iter()
                    .filter(|tag| !observed_tags.contains(tag))
                    .cloned()
                    .collect::<Vec<_>>();
                let mut parts = Vec::new();
                if !missing.is_empty() {
                    parts.push(format!("missing [{}]", missing.join(", ")));
                }
                if self.tags_match == TagMatch::Exact {
                    let unexpected = observed_tags
                        .iter()
                        .filter(|tag| !self.tags.contains(tag))
                        .cloned()
                        .collect::<Vec<_>>();
                    if !unexpected.is_empty() {
                        parts.push(format!("unexpected [{}]", unexpected.join(", ")));
                    }
                }
                format!("tags: {}", parts.join(", "))
            }
            Mismatch::Type => format!(
                "type: expected {}",
                self.metric_type.map(|t| t.to_string()).unwrap_or_default()
            ),
            Mismatch::Points => {
                let held = metric.raw_values();
                let listed = held
                    .iter()
                    .take(MAX_LISTED_POINTS)
                    .map(|(timestamp, value)| format!("({} => {})", timestamp, get_formatted_metric_value(value)))
                    .collect::<Vec<_>>();
                format!(
                    "points: expected [{}], holds [{}{}]",
                    self.points
                        .iter()
                        .map(ExpectedPoint::describe)
                        .collect::<Vec<_>>()
                        .join(", "),
                    listed.join(", "),
                    if held.len() > MAX_LISTED_POINTS { ", ..." } else { "" }
                )
            }
            Mismatch::Value => format!("value: expected {}", self.value.unwrap_or_default()),
            Mismatch::AbsentTagKeys => format!(
                "absent_tag_keys: holds [{}]",
                self.absent_tags(metric).cloned().collect::<Vec<_>>().join(", ")
            ),
        }
    }

    /// Writes the criteria as `name=..., metric_type=..., points=[..], value=..., tags=[..], tags_match=...,
    /// absent_tag_keys=[..]`, leaving out each optional field that they don't set.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(name) = &self.name {
            parts.push(format!("name={}", name));
        }
        if let Some(metric_type) = self.metric_type {
            parts.push(format!("metric_type={}", metric_type));
        }
        if !self.points.is_empty() {
            parts.push(format!(
                "points=[{}]",
                self.points
                    .iter()
                    .map(ExpectedPoint::describe)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some(value) = self.value {
            parts.push(format!("value={}", value));
        }
        // An empty exact set still constrains the context, so it is always shown.
        if !self.tags.is_empty() || self.tags_match == TagMatch::Exact {
            parts.push(format!("tags=[{}]", self.tags.join(", ")));
        }
        parts.push(
            match self.tags_match {
                TagMatch::Subset => "tags_match=subset",
                TagMatch::Exact => "tags_match=exact",
            }
            .to_string(),
        );
        if !self.absent_tag_keys.is_empty() {
            parts.push(format!("absent_tag_keys=[{}]", self.absent_tag_keys.join(", ")));
        }
        parts.join(", ")
    }
}

/// Returns the key of `tag`: the part before the first colon, or the whole tag if it holds none.
pub fn tag_key(tag: &str) -> &str {
    tag.split_once(':').map_or(tag, |(key, _)| key)
}

/// Returns whether `observed` equals `expected`, read as a value of the observed type.
///
/// A rate is compared at its own interval. A sketch has no single value, so it never matches.
fn value_matches(observed: &MetricValue, expected: f64) -> bool {
    // Compare through `MetricValue` so float comparison stays owned by stele.
    match observed {
        MetricValue::Count { .. } => *observed == MetricValue::Count { value: expected },
        MetricValue::Gauge { .. } => *observed == MetricValue::Gauge { value: expected },
        MetricValue::Rate { interval, .. } => {
            *observed
                == MetricValue::Rate {
                    interval: *interval,
                    value: expected,
                }
        }
        MetricValue::Sketch { .. } => false,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};
    use stele::Metric;

    use super::*;
    use crate::steps::intake::fixtures::{count, gauge, metric, rate};

    fn normalized(metrics: &[Metric]) -> NormalizedMetrics {
        NormalizedMetrics::from_stele_metrics(metrics).0
    }

    fn criteria(
        name: &str, metric_type: Option<MetricType>, value: Option<f64>, tags: &[&str], tags_match: TagMatch,
    ) -> MetricCriteria {
        MetricCriteria::new(
            Some(name.to_string()),
            tags.iter().map(|t| t.to_string()).collect(),
            tags_match,
            metric_type,
            value,
            Vec::new(),
        )
        .expect("criteria should build")
    }

    fn subset(name: &str, metric_type: Option<MetricType>, value: Option<f64>, tags: &[&str]) -> MetricCriteria {
        criteria(name, metric_type, value, tags, TagMatch::Subset)
    }

    fn exact(name: &str, tags: &[&str]) -> MetricCriteria {
        criteria(name, None, None, tags, TagMatch::Exact)
    }

    #[test]
    fn other_tags_replace_the_expected_tags_and_nothing_else() {
        let observed = normalized(&[metric("some.gauge", &["a:1", "b:2"], &[gauge(7.0)])]);
        let expected = criteria(
            "some.gauge",
            Some(MetricType::Gauge),
            Some(7.0),
            &["a:1"],
            TagMatch::Exact,
        );

        assert!(!expected.is_met_by(&observed));
        let replaced = expected.with_tags(vec!["b:2".to_string(), "a:1".to_string(), "a:1".to_string()]);
        assert!(replaced.is_met_by(&observed));
        assert_eq!(
            replaced.describe(),
            expected.describe().replace("tags=[a:1]", "tags=[a:1, b:2]")
        );
    }

    #[test]
    fn name_only_criteria_matches_on_name_alone() {
        let observed = normalized(&[metric("some.counter", &["env:test"], &[count(3.0)])]);

        assert!(subset("some.counter", None, None, &[]).is_met_by(&observed));
        assert!(!subset("other.counter", None, None, &[]).is_met_by(&observed));
    }

    #[test]
    fn type_and_value_must_hold_for_the_same_normalized_context() {
        let observed = normalized(&[
            metric("some.metric", &[], &[count(3.0)]),
            metric("some.metric", &[], &[gauge(7.0)]),
        ]);
        let met = |metric_type, value| subset("some.metric", Some(metric_type), Some(value), &[]).is_met_by(&observed);

        assert!(met(MetricType::Count, 3.0));
        assert!(met(MetricType::Gauge, 7.0));

        // Each criterion holds for one context, but no single context satisfies both.
        assert!(!met(MetricType::Count, 7.0));
        assert!(!met(MetricType::Gauge, 3.0));

        // The same tags with a different type are separate contexts, so their values are never summed.
        assert!(!subset("some.metric", None, Some(10.0), &[]).is_met_by(&observed));
    }

    #[test]
    fn a_value_split_across_flushes_matches_its_total_not_a_partial_sum() {
        let both_flushes = normalized(&[
            metric("some.counter", &[], &[rate(0.3)]),
            metric("some.counter", &[], &[rate(0.3)]),
        ]);
        let first_flush = normalized(&[metric("some.counter", &[], &[rate(0.3)])]);
        let total = subset("some.counter", Some(MetricType::Rate), Some(0.6), &[]);
        let partial = subset("some.counter", Some(MetricType::Rate), Some(0.3), &[]);

        assert!(total.is_met_by(&both_flushes));
        assert!(!partial.is_met_by(&both_flushes));
        assert!(!total.is_met_by(&first_flush));
    }

    #[test]
    fn contexts_that_each_fall_short_are_not_summed() {
        let observed = normalized(&[
            metric("some.counter", &["shard:a"], &[rate(0.3)]),
            metric("some.counter", &["shard:b"], &[rate(0.3)]),
        ]);

        assert!(!subset("some.counter", None, Some(0.6), &[]).is_met_by(&observed));
        assert!(subset("some.counter", None, Some(0.3), &[]).is_met_by(&observed));
    }

    #[test]
    fn subset_and_exact_tag_matching() {
        let tagged = normalized(&[metric("m", &["source:s", "host:h"], &[gauge(1.0)])]);
        let untagged = normalized(&[metric("m", &[], &[gauge(1.0)])]);

        // Subset allows extra tags, including the host tag.
        assert!(subset("m", None, None, &["source:s"]).is_met_by(&tagged));
        assert!(subset("m", None, None, &["host:h"]).is_met_by(&tagged));
        assert!(!subset("m", None, None, &["source:other"]).is_met_by(&tagged));

        // Exact treats the host as a tag like any other.
        assert!(!exact("m", &["source:s"]).is_met_by(&tagged));
        assert!(exact("m", &["host:h", "source:s"]).is_met_by(&tagged));

        // Expected tags are sorted and deduplicated like observed ones.
        assert!(exact("m", &["source:s", "host:h", "source:s"]).is_met_by(&tagged));

        // An empty set matches any context under subset, but only an untagged one under exact.
        assert!(subset("m", None, None, &[]).is_met_by(&tagged));
        assert!(!exact("m", &[]).is_met_by(&tagged));
        assert!(exact("m", &[]).is_met_by(&untagged));
    }

    #[test]
    fn a_value_combined_with_a_sketch_type_is_rejected() {
        let build = |metric_type, value| {
            MetricCriteria::new(
                Some("some.sketch".to_string()),
                Vec::new(),
                TagMatch::Subset,
                metric_type,
                value,
                Vec::new(),
            )
        };
        let Err(error) = build(Some(MetricType::Sketch), Some(1.0)) else {
            panic!("value with a sketch type should be rejected");
        };
        assert!(
            error.contains("can't combine `value` with `metric_type: sketch`"),
            "unexpected error: {}",
            error
        );

        // Each one alone is valid.
        assert!(build(Some(MetricType::Sketch), None).is_ok());
        assert!(build(None, Some(1.0)).is_ok());
    }
    #[test]
    fn criteria_without_a_name_match_a_context_of_any_name_and_need_tags() {
        let observed = normalized(&[
            metric("app.a", &["env:x"], &[gauge(1.0)]),
            metric("app.b", &["env:x", "kube_container_name:load"], &[count(f64::NAN)]),
        ]);
        let any_name = |tags: &[&str]| {
            MetricCriteria::new(
                None,
                tags.iter().map(|t| t.to_string()).collect(),
                TagMatch::Subset,
                None,
                None,
                Vec::new(),
            )
        };

        let load = any_name(&["kube_container_name:load"]).expect("criteria should build");
        assert!(load.is_met_by(&observed));
        assert_eq!(load.describe(), "tags=[kube_container_name:load], tags_match=subset");
        assert!(!any_name(&["kube_container_name:other"]).unwrap().is_met_by(&observed));

        let Err(error) = any_name(&[]) else {
            panic!("criteria without a name or tags should be rejected");
        };
        assert!(error.contains("without a `name` needs `tags`"), "{}", error);
    }

    fn without(name: Option<&str>, tags: &[&str], value: Option<f64>, keys: &[&str]) -> Result<MetricCriteria, String> {
        MetricCriteria::new(
            name.map(str::to_string),
            tags.iter().map(|t| t.to_string()).collect(),
            TagMatch::Subset,
            None,
            value,
            keys.iter().map(|k| k.to_string()).collect(),
        )
    }

    #[test]
    fn every_context_that_meets_the_rest_must_lack_the_absent_keys() {
        let filtered = normalized(&[
            metric("m", &["env:prod"], &[gauge(1.0)]),
            metric("m", &["env:staging", "version:v1"], &[gauge(1.0)]),
        ]);
        let unfiltered = normalized(&[
            metric("m", &["env:prod"], &[gauge(1.0)]),
            metric("m", &["env:staging", "pod:pod-a"], &[gauge(1.0)]),
        ]);
        let no_pod = without(Some("m"), &[], None, &["pod"]).expect("criteria should build");

        assert!(no_pod.is_met_by(&filtered));
        // One context without the key does not hide another that holds it.
        assert!(!no_pod.is_met_by(&unfiltered));
        assert_eq!(no_pod.holding_absent_keys(&unfiltered).len(), 1);
        // A key that only some contexts hold is not a match on the key alone.
        assert!(!without(Some("m"), &[], None, &["env"]).unwrap().is_met_by(&filtered));

        // Absence alone does not meet the criteria: a context must meet the rest.
        assert!(!no_pod.is_met_by(&normalized(&[])));
        assert!(!no_pod.is_met_by(&normalized(&[metric("other", &[], &[gauge(1.0)])])));
    }

    #[test]
    fn a_context_that_fails_another_criterion_may_hold_an_absent_key() {
        let observed = normalized(&[
            metric("m", &["env:prod"], &[gauge(1.0)]),
            metric("m", &["env:staging", "pod:pod-a"], &[gauge(2.0)]),
        ]);

        assert!(without(Some("m"), &[], Some(1.0), &["pod"])
            .unwrap()
            .is_met_by(&observed));
        assert!(without(Some("m"), &["env:prod"], None, &["pod"])
            .unwrap()
            .is_met_by(&observed));
        assert!(!without(Some("m"), &[], Some(2.0), &["pod"])
            .unwrap()
            .is_met_by(&observed));

        // Without a name, a context of any name that holds the tags counts.
        let any_name = without(None, &["env:staging"], None, &["pod"]).unwrap();
        assert!(!any_name.is_met_by(&observed));
    }

    #[test]
    fn absent_keys_are_described_and_their_tags_listed() {
        let observed = normalized(&[metric("m", &["env:prod", "pod:pod-a", "pod:pod-b"], &[gauge(1.0)])]);
        let criteria = without(Some("m"), &["env:prod"], None, &["pod", "pod", "kube_container_name"]).unwrap();

        assert_eq!(
            criteria.describe(),
            "name=m, tags=[env:prod], tags_match=subset, absent_tag_keys=[kube_container_name, pod]"
        );
        let metric = &observed.metrics()[0];
        assert_eq!(criteria.mismatch(metric), Some(Mismatch::AbsentTagKeys));
        assert_eq!(
            criteria.describe_mismatch(Mismatch::AbsentTagKeys, metric),
            "absent_tag_keys: holds [pod:pod-a, pod:pod-b]"
        );
    }

    #[test]
    fn absent_keys_that_are_not_keys_or_contradict_the_tags_are_rejected() {
        for (tags, key, expected) in [
            (&[][..], "pod:pod-a", "write a tag key alone"),
            (&[][..], "", "write a tag key alone"),
            (&["pod:pod-a"][..], "pod", "but `tags` expects `pod:pod-a`"),
        ] {
            let Err(error) = without(Some("m"), tags, None, &[key]) else {
                panic!("`{}` should be rejected", key);
            };
            assert!(error.contains(expected), "{}", error);
        }
    }

    /// A metric whose points have the given timestamps, in seconds.
    fn stamped(name: &str, points: &[(u64, Value)]) -> Metric {
        serde_json::from_value(json!({"context": {"name": name, "tags": []}, "values": points}))
            .expect("metric should deserialize")
    }

    fn with_points(name: &str, metric_type: Option<MetricType>, points: &[(u64, f64, Option<u64>)]) -> MetricCriteria {
        subset(name, metric_type, None, &[])
            .with_points(
                points
                    .iter()
                    .map(|(timestamp, value, interval)| ExpectedPoint::new(*timestamp, *value, *interval))
                    .collect(),
            )
            .expect("criteria should build")
    }

    #[test]
    fn points_must_be_exactly_the_raw_points_in_any_order() {
        let gauges = normalized(&[stamped("g", &[(100, gauge(3.0)), (100, gauge(7.0))])]);
        let both = with_points("g", Some(MetricType::Gauge), &[(100, 7.0, None), (100, 3.0, None)]);
        assert!(both.is_met_by(&gauges));

        // The other dump order meets the same points.
        let reversed = normalized(&[stamped("g", &[(100, gauge(7.0)), (100, gauge(3.0))])]);
        assert!(both.is_met_by(&reversed));

        // An aggregator keeps one gauge point at a timestamp, so one point fails.
        let collapsed = normalized(&[stamped("g", &[(100, gauge(7.0))])]);
        assert!(!both.is_met_by(&collapsed));
        let metric = &collapsed.metrics()[0];
        assert_eq!(both.mismatch(metric), Some(Mismatch::Points));
        assert_eq!(
            both.describe_mismatch(Mismatch::Points, metric),
            "points: expected [(100 => 7), (100 => 3)], holds [(100 => gauge(7))]"
        );
        assert_eq!(
            both.describe(),
            "name=g, metric_type=gauge, points=[(100 => 7), (100 => 3)], tags_match=subset"
        );
    }

    #[test]
    fn a_missing_extra_duplicate_shifted_or_wrong_point_fails() {
        let expected = with_points("g", None, &[(100, 3.0, None), (100, 7.0, None)]);
        for (case, points) in [
            ("missing", vec![(100, gauge(3.0))]),
            ("extra", vec![(100, gauge(3.0)), (100, gauge(7.0)), (110, gauge(1.0))]),
            (
                "duplicate",
                vec![(100, gauge(3.0)), (100, gauge(7.0)), (100, gauge(7.0))],
            ),
            (
                "duplicate in place of another",
                vec![(100, gauge(7.0)), (100, gauge(7.0))],
            ),
            ("shifted", vec![(100, gauge(3.0)), (101, gauge(7.0))]),
            ("wrong value", vec![(100, gauge(3.0)), (100, gauge(8.0))]),
            (
                "slightly wrong value",
                vec![(100, gauge(3.0)), (100, gauge(7.000_000_01))],
            ),
        ] {
            let observed = normalized(&[stamped("g", &points)]);
            assert!(!expected.is_met_by(&observed), "{} point should fail", case);
        }
    }

    #[test]
    fn the_interval_of_a_rate_point_is_checked_when_set() {
        let observed = normalized(&[stamped("r", &[(100, rate(2.0))])]);
        assert!(with_points("r", Some(MetricType::Rate), &[(100, 2.0, Some(10))]).is_met_by(&observed));
        assert!(with_points("r", Some(MetricType::Rate), &[(100, 2.0, None)]).is_met_by(&observed));
        assert!(!with_points("r", Some(MetricType::Rate), &[(100, 2.0, Some(60))]).is_met_by(&observed));
        assert!(!with_points("r", Some(MetricType::Rate), &[(100, 0.5, Some(10))]).is_met_by(&observed));
    }

    #[test]
    fn points_that_conflict_with_other_fields_are_rejected() {
        let point = || vec![ExpectedPoint::new(100, 2.0, None)];
        for (criteria, expected) in [
            (
                subset("m", None, Some(2.0), &[]).with_points(point()),
                "combine `points` with `value`",
            ),
            (
                subset("m", Some(MetricType::Sketch), None, &[]).with_points(point()),
                "combine `points` with `metric_type: sketch`",
            ),
            (
                subset("m", Some(MetricType::Gauge), None, &[]).with_points(vec![ExpectedPoint::new(
                    100,
                    2.0,
                    Some(10),
                )]),
                "needs `metric_type: rate`",
            ),
        ] {
            let Err(error) = criteria else {
                panic!("criteria should be rejected: {}", expected);
            };
            assert!(error.contains(expected), "{}", error);
        }
    }

    #[test]
    fn written_criteria_hold_the_tags_as_written_until_filled() {
        let mut written: WrittenCriteria =
            serde_saphyr::from_str(r#"{tags: [kube_container_name:load, "container_id:{{ load.container_id }}"]}"#)
                .expect("criteria should parse");
        assert_eq!(
            written.criteria.tags(),
            ["container_id:{{ load.container_id }}", "kube_container_name:load"]
        );

        written
            .fill(|tag| Ok::<_, String>(tag.text().replace("{{ load.container_id }}", "abc")))
            .unwrap();
        assert_eq!(
            written.criteria.tags(),
            ["container_id:abc", "kube_container_name:load"]
        );
        assert_eq!(written.criteria.name(), None);

        let written: WrittenCriteria =
            serde_saphyr::from_str("{name: m, absent_tag_keys: [pod]}").expect("criteria should parse");
        assert_eq!(
            written.criteria.describe(),
            "name=m, tags_match=subset, absent_tag_keys=[pod]"
        );

        let written: WrittenCriteria = serde_saphyr::from_str(
            "{name: m, metric_type: rate, points: [{timestamp: 1656582003, value: 2.0, interval: 10}]}",
        )
        .expect("criteria should parse");
        assert_eq!(
            written.criteria.describe(),
            "name=m, metric_type=rate, points=[(1656582003 => 2 over 10s)], tags_match=subset"
        );
    }
}
