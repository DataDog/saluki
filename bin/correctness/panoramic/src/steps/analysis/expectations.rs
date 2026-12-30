//! What each side of a comparison must hold, checked before the sides are compared.
//!
//! Two sides that hold nothing are equal, and so are two sides that hold the same unrelated records. A case lists what
//! each side must hold. The analysis checks each side against the list first, and names the side and the expectation
//! that the side leaves unmet.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::num::NonZeroUsize;

use saluki_error::{generic_error, GenericError};
use serde::{
    de::{self, value::MapAccessDeserializer},
    Deserialize, Deserializer,
};
use serde_json::Value;
use stele::{Log, Span};
use tracing::error;

use crate::steps::intake::metrics::NormalizedMetrics;
use crate::steps::intake::{tag_key, MetricCriteria, Mismatch};

/// What an unmet expectation calls the side that holds the baseline's data.
pub(super) const BASELINE: &str = "baseline";

/// What an unmet expectation calls the side that holds the comparison's data.
pub(super) const COMPARISON: &str = "comparison";

/// The maximum number of series with the expected name, tags with the key of an expected tag, span names of the
/// expected service, or selected logs, that an unmet expectation lists.
const MAX_LISTED: usize = 3;

/// The maximum number of characters of a tag value that an unmet expectation shows.
const MAX_SHOWN_CHARS: usize = 160;

/// What each side must hold of metrics. The `metrics` section of a `compare` step sets these fields.
///
/// Every field is optional. A series count is the number of metric contexts, by type, that remain after the
/// internal-name filter, so internal telemetry never counts toward it.
#[derive(Clone, Debug, Default)]
pub struct MetricsExpectations {
    /// The minimum number of series that each side is expected to hold after the internal-name filter.
    pub min_series: Option<NonZeroUsize>,

    /// Criteria that one series of each side must meet, one entry for each. A criterion names a metric, and it can add
    /// tags, a type and a value, as `intake_has_metric` does. A criterion without a name sets tags, and a series of any
    /// name can meet it. A criterion can also set absent tag keys, which no series that meets the rest of it may hold.
    pub series: Vec<MetricCriteria>,

    /// Series that neither side may hold, one entry for each. No series of a side may meet an entry.
    pub absent: Vec<AbsentSeries>,
}

impl MetricsExpectations {
    /// Checks both sides, which the internal-name filter has already cleaned.
    ///
    /// # Errors
    ///
    /// If a side leaves an expectation unmet, an error is returned with one line of details for each unmet
    /// expectation. Each line names the side.
    pub fn check(
        &self, baseline: &NormalizedMetrics, comparison: &NormalizedMetrics,
    ) -> Result<(), (GenericError, Vec<String>)> {
        require_met(self.unmet(BASELINE, baseline), self.unmet(COMPARISON, comparison))
    }

    /// Returns a line for each expectation that the series of `side` leave unmet.
    fn unmet(&self, side: &str, series: &NormalizedMetrics) -> Vec<String> {
        let mut unmet = Vec::new();

        if let Some(min_series) = self.min_series.filter(|min| series.len() < min.get()) {
            unmet.push(format!(
                "The {} holds {} series after the internal-name filter, but `min_series` is {}.",
                side,
                series.len(),
                min_series
            ));
        }

        for (idx, criteria) in self.series.iter().enumerate() {
            if criteria.is_met_by(series) {
                continue;
            }
            let holding = criteria.holding_absent_keys(series);
            if !holding.is_empty() {
                let listed = holding
                    .iter()
                    .take(MAX_LISTED)
                    .map(|metric| {
                        let failure = criteria.describe_mismatch(Mismatch::AbsentTagKeys, metric);
                        format!("{} ({}) fails {}", metric.context(), metric.value_type(), failure)
                    })
                    .collect::<Vec<_>>();
                unmet.push(format!(
                    "The {} holds {} series that meet `series[{}]` ({}) but for `absent_tag_keys`: {}{}.",
                    side,
                    holding.len(),
                    idx,
                    criteria.describe(),
                    listed.join("; "),
                    if holding.len() > MAX_LISTED { "; and more" } else { "" }
                ));
            } else {
                unmet.push(format!(
                    "The {} holds no series that meets `series[{}]` ({}): {}.",
                    side,
                    idx,
                    criteria.describe(),
                    describe_held(criteria, series)
                ));
            }
        }

        for (idx, unexpected) in self.absent.iter().enumerate() {
            let held = series
                .metrics()
                .iter()
                .filter(|metric| unexpected.is_met_by(metric.context().name()))
                .collect::<Vec<_>>();
            if held.is_empty() {
                continue;
            }
            let listed = held
                .iter()
                .take(MAX_LISTED)
                .map(|metric| format!("{} ({})", metric.context(), metric.value_type()))
                .collect::<Vec<_>>();
            unmet.push(format!(
                "The {} holds {} series that meet `absent[{}]` ({}), but it must hold none: {}{}.",
                side,
                held.len(),
                idx,
                unexpected.describe(),
                listed.join("; "),
                if held.len() > MAX_LISTED { "; and more" } else { "" }
            ));
        }

        unmet
    }
}

/// A series that neither side may hold, by its full name or by a prefix of its name.
///
/// A case writes the map `{name: ...}` or `{name_prefix: ...}`. The entry looks at the name alone, so it covers every
/// series of the name, whatever its tags and type.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(try_from = "AbsentSeriesFields")]
pub enum AbsentSeries {
    /// A series with this name.
    Name(String),

    /// A series whose name starts with this prefix.
    NamePrefix(String),
}

/// The fields of [`AbsentSeries`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AbsentSeriesFields {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    name_prefix: Option<String>,
}

impl TryFrom<AbsentSeriesFields> for AbsentSeries {
    type Error = String;

    fn try_from(fields: AbsentSeriesFields) -> Result<Self, Self::Error> {
        match (fields.name, fields.name_prefix) {
            (Some(name), None) if !name.is_empty() => Ok(Self::Name(name)),
            (None, Some(prefix)) if !prefix.is_empty() => Ok(Self::NamePrefix(prefix)),
            _ => Err("an `absent` series needs one of `name` and `name_prefix`, and it must not be empty".to_string()),
        }
    }
}

impl AbsentSeries {
    /// Returns the name or the prefix that the entry sets.
    pub fn text(&self) -> &str {
        match self {
            Self::Name(text) | Self::NamePrefix(text) => text,
        }
    }

    /// Returns whether a series named `name` meets the entry.
    fn is_met_by(&self, name: &str) -> bool {
        match self {
            Self::Name(expected) => name == expected,
            Self::NamePrefix(prefix) => name.starts_with(prefix.as_str()),
        }
    }

    /// Writes the entry as `name=...` or `name_prefix=...`.
    fn describe(&self) -> String {
        match self {
            Self::Name(name) => format!("name={}", name),
            Self::NamePrefix(prefix) => format!("name_prefix={}", prefix),
        }
    }
}

/// What each side must hold of traces. The `traces` section of a `compare` step sets these fields.
///
/// Every field is optional. A trace is a distinct trace ID among the spans of a side.
#[derive(Clone, Debug, Default)]
pub struct TracesExpectations {
    /// The minimum number of traces that each side is expected to hold.
    pub min_traces: Option<NonZeroUsize>,

    /// The maximum number of traces that each side is expected to hold.
    pub max_traces: Option<NonZeroUsize>,

    /// The minimum number of spans that each side is expected to hold.
    pub min_spans: Option<NonZeroUsize>,

    /// The maximum number of spans that each side is expected to hold.
    pub max_spans: Option<NonZeroUsize>,

    /// Spans that each side must hold, one entry for each. A span of the side must meet every field of an entry.
    pub spans: Vec<ExpectedSpan>,

    /// Spans that neither side may hold, one entry for each. No span of a side may meet every field of an entry.
    pub absent: Vec<AbsentSpan>,

    /// The minimum number of APM stats groups that each side is expected to hold. A group is one aggregation key,
    /// whatever its buckets.
    ///
    /// It applies only when the step compares stats.
    pub min_stats_groups: Option<NonZeroUsize>,

    /// The maximum number of APM stats groups that each side is expected to hold.
    ///
    /// It applies only when the step compares stats.
    pub max_stats_groups: Option<NonZeroUsize>,
}

/// What one side of a trace comparison holds.
pub struct HeldTraces<'a> {
    /// The spans of the side, by span ID.
    pub spans: &'a HashMap<u64, Span>,

    /// The number of distinct trace IDs among the spans.
    pub traces: usize,

    /// The number of groups of APM stats.
    pub stats_groups: usize,
}

impl TracesExpectations {
    /// Checks both sides.
    ///
    /// # Errors
    ///
    /// If a side leaves an expectation unmet, an error is returned with one line of details for each unmet
    /// expectation. Each line names the side.
    pub fn check(
        &self, baseline: &HeldTraces<'_>, comparison: &HeldTraces<'_>,
    ) -> Result<(), (GenericError, Vec<String>)> {
        require_met(self.unmet(BASELINE, baseline), self.unmet(COMPARISON, comparison))
    }

    /// Returns a line for each expectation that `held` leaves unmet.
    fn unmet(&self, side: &str, held: &HeldTraces<'_>) -> Vec<String> {
        let mut unmet = Vec::new();

        let counts = [
            ("traces", "min_traces", held.traces, self.min_traces),
            ("spans", "min_spans", held.spans.len(), self.min_spans),
            (
                "stats groups",
                "min_stats_groups",
                held.stats_groups,
                self.min_stats_groups,
            ),
        ];
        for (what, key, found, min) in counts {
            if let Some(min) = min.filter(|min| found < min.get()) {
                unmet.push(format!(
                    "The {} holds {} {}, but `{}` is {}.",
                    side, found, what, key, min
                ));
            }
        }

        let limits = [
            ("traces", "max_traces", held.traces, self.max_traces),
            ("spans", "max_spans", held.spans.len(), self.max_spans),
            (
                "stats groups",
                "max_stats_groups",
                held.stats_groups,
                self.max_stats_groups,
            ),
        ];
        for (what, key, found, max) in limits {
            if let Some(max) = max.filter(|max| found > max.get()) {
                unmet.push(format!(
                    "The {} holds {} {}, but `{}` is {}.",
                    side, found, what, key, max
                ));
            }
        }

        for (idx, expected) in self.spans.iter().enumerate() {
            let met = expected.is_met_by_side(held.spans);
            if expected.applies_to(side) {
                if !met {
                    unmet.push(format!(
                        "The {} holds no span that meets `spans[{}]` ({}): {}.",
                        side,
                        idx,
                        expected.describe(),
                        expected.describe_held(held.spans)
                    ));
                }
            } else if met {
                // An entry for one side also holds on the other, so `side` no longer separates them. A known
                // difference goes stale when the gap closes, and this makes the entry go stale with it.
                unmet.push(format!(
                    "The {} meets `spans[{}]` ({}) too, but the entry is `side: {}`. Drop `side`, so that the entry \
                     holds both sides.",
                    side,
                    idx,
                    expected.describe(),
                    expected.side_name()
                ));
            }
        }

        for (idx, unexpected) in self.absent.iter().enumerate() {
            let held = held.spans.values().filter(|span| unexpected.is_met_by(span)).count();
            if held > 0 {
                unmet.push(format!(
                    "The {} holds {} span(s) that meet `absent[{}]` ({}), but it must hold none.",
                    side,
                    held,
                    idx,
                    unexpected.describe()
                ));
            }
        }

        unmet
    }
}

/// A span that a side must hold, by its service, its operation name, its resource, its `meta` tags, its `metrics` and
/// its chunk and payload.
///
/// The service, the name and the resource select the spans of a side, and the other fields say what every selected
/// span must hold: the `meta` tags and the `metrics` of the span, the `priority`, the `dropped_trace` mark and the
/// `chunk_tags` of the trace chunk that holds it, and the `env` of the Agent payload that holds it. A side meets the
/// entry when it selects at least one span and every selected span meets every one of them, so a second span that
/// leaks what the first one scrubbed fails it. A failure names the fields that a selected span holds wrong, so a field
/// that a side should have scrubbed shows its value.
///
/// An entry applies to both sides, unless it sets `side`. A side-specific entry holds one side to a value that the
/// other side does not yet produce, while a known difference covers the gap between them. When the other side meets the
/// entry too, the entry is stale, and the step fails until the entry drops `side`.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "ExpectedSpanFields")]
pub struct ExpectedSpan {
    service: String,
    name: Option<String>,
    resource: Option<String>,
    meta: BTreeMap<String, MetaExpectation>,
    metrics: BTreeMap<String, MetricExpectation>,
    priority: Option<i32>,
    dropped_trace: Option<bool>,
    chunk_tags: BTreeMap<String, MetaExpectation>,
    env: Option<String>,
    side: Option<Side>,
}

/// A span that neither side may hold, by its service, its operation name and its resource.
///
/// A span meets the entry when it has the service, and the name and the resource if the entry sets them. The entry
/// takes no `meta`, no `metrics`, no chunk field and no `side`: `not_contains` would turn around, since it holds a tag
/// that is present and lacks the value, and a span that one side drops is one that both sides drop.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "ExpectedSpanFields")]
pub struct AbsentSpan(ExpectedSpan);

impl TryFrom<ExpectedSpanFields> for AbsentSpan {
    type Error = String;

    fn try_from(fields: ExpectedSpanFields) -> Result<Self, Self::Error> {
        if !fields.meta.is_empty() || !fields.metrics.is_empty() || fields.has_chunk_checks() || fields.side.is_some() {
            return Err(format!(
                "an `absent` span of service '{}' takes a `name` and a `resource`, but no `meta`, no chunk check \
                 (`priority`, `dropped_trace`, `chunk_tags` or `env`), no `metrics` and no `side`: a span that must not \
                 exist has no tags to check, and both sides must drop it",
                fields.service
            ));
        }
        if fields.name.is_none() && fields.resource.is_none() {
            return Err(format!(
                "an `absent` span of service '{}' needs a `name` or a `resource`: any span of the service would \
                 meet it",
                fields.service
            ));
        }

        ExpectedSpan::try_from(fields).map(Self)
    }
}

impl AbsentSpan {
    /// Returns the service of the absent span.
    pub fn service(&self) -> &str {
        self.0.service()
    }

    /// Returns whether `span` has the service, the name and the resource that the entry sets.
    fn is_met_by(&self, span: &Span) -> bool {
        self.0.selects(span)
    }

    /// Writes the entry as `service=.., name=.., resource=..`, leaving out what it doesn't set.
    fn describe(&self) -> String {
        self.0.describe()
    }
}

/// The side that an entry applies to.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Side {
    Baseline,
    Comparison,
}

impl Side {
    /// Returns the name that an unmet expectation gives the side.
    fn name(self) -> &'static str {
        match self {
            Self::Baseline => BASELINE,
            Self::Comparison => COMPARISON,
        }
    }

    /// Returns the name of the side that an entry with `side` is for, or `both` if it sets none.
    fn name_of(side: Option<Self>) -> &'static str {
        side.map_or("both", Self::name)
    }

    /// Returns whether an entry with `side` applies to the side named `name`.
    fn includes(side: Option<Self>, name: &str) -> bool {
        side.is_none_or(|only| only.name() == name)
    }
}

/// The fields of [`ExpectedSpan`], as a case writes them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedSpanFields {
    service: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    meta: BTreeMap<String, MetaExpectation>,
    #[serde(default)]
    metrics: BTreeMap<String, MetricExpectation>,
    #[serde(default)]
    priority: Option<i32>,
    #[serde(default)]
    dropped_trace: Option<bool>,
    #[serde(default)]
    chunk_tags: BTreeMap<String, MetaExpectation>,
    #[serde(default)]
    env: Option<String>,
    #[serde(default)]
    side: Option<Side>,
}

impl ExpectedSpanFields {
    /// Returns whether the entry checks the trace chunk or the Agent payload of the span.
    fn has_chunk_checks(&self) -> bool {
        self.priority.is_some() || self.dropped_trace.is_some() || !self.chunk_tags.is_empty() || self.env.is_some()
    }
}

impl TryFrom<ExpectedSpanFields> for ExpectedSpan {
    type Error = String;

    fn try_from(fields: ExpectedSpanFields) -> Result<Self, Self::Error> {
        if fields.name.is_none() && fields.resource.is_none() && fields.meta.is_empty() {
            return Err(format!(
                "a span of service '{}' needs a `name`, a `resource` or a `meta` tag: any span of the service would \
                 meet it",
                fields.service
            ));
        }

        Ok(Self {
            service: fields.service,
            name: fields.name,
            resource: fields.resource,
            meta: fields.meta,
            metrics: fields.metrics,
            priority: fields.priority,
            dropped_trace: fields.dropped_trace,
            chunk_tags: fields.chunk_tags,
            env: fields.env,
            side: fields.side,
        })
    }
}

impl ExpectedSpan {
    /// Fills in the references in `meta` values with `fill`.
    ///
    /// # Errors
    ///
    /// If `fill` fails for a value, its error is returned.
    pub(super) fn fill_meta<E>(&mut self, mut fill: impl FnMut(&str) -> Result<String, E>) -> Result<(), E> {
        for criterion in self.meta.values_mut() {
            if let MetaExpectation::Value { equals, not_contains } = criterion {
                for value in [equals, not_contains].into_iter().flatten() {
                    *value = fill(value)?;
                }
            }
        }
        Ok(())
    }

    /// Returns the service of the expected span.
    pub fn service(&self) -> &str {
        &self.service
    }

    /// Returns whether the entry applies to both sides.
    pub fn applies_to_both(&self) -> bool {
        self.side.is_none()
    }

    /// Returns the name of the side that the entry is for, or `both` if it sets none.
    fn side_name(&self) -> &'static str {
        Side::name_of(self.side)
    }

    /// Returns whether the entry applies to the side named `side`.
    fn applies_to(&self, side: &str) -> bool {
        Side::includes(self.side, side)
    }

    /// Returns whether `span` has the service, the name and the resource that the expectation sets.
    fn selects(&self, span: &Span) -> bool {
        span.service() == self.service
            && self.name.as_deref().is_none_or(|name| span.name() == name)
            && self
                .resource
                .as_deref()
                .is_none_or(|resource| span.resource() == resource)
    }

    /// Returns whether the entry checks more of a selected span than its service, name and resource.
    fn checks_selected_spans(&self) -> bool {
        !self.meta.is_empty()
            || !self.metrics.is_empty()
            || self.priority.is_some()
            || self.dropped_trace.is_some()
            || !self.chunk_tags.is_empty()
            || self.env.is_some()
    }

    /// Returns a line for each `meta` tag, each metric, and each field of the chunk, of `span` that the expectation
    /// leaves unmet.
    fn mismatches(&self, span: &Span) -> Vec<String> {
        let mut mismatches = tag_mismatches("meta", &self.meta, |key| span.get_meta_field(key));
        mismatches.extend(self.metrics.iter().filter_map(|(key, expected)| {
            expected
                .mismatch(span.get_metrics_field(key))
                .map(|mismatch| format!("`metrics.{}` {}", key, mismatch))
        }));
        if let Some(expected) = self.priority.filter(|expected| *expected != span.priority()) {
            mismatches.push(format!("`priority` is `{}`, not `{}`", span.priority(), expected));
        }
        if let Some(expected) = self.dropped_trace.filter(|expected| *expected != span.dropped_trace()) {
            mismatches.push(format!(
                "`dropped_trace` is `{}`, not `{}`",
                span.dropped_trace(),
                expected
            ));
        }
        mismatches.extend(tag_mismatches("chunk_tags", &self.chunk_tags, |key| {
            span.chunk_tag(key)
        }));
        if let Some(expected) = &self.env {
            let env = span.agent_env();
            if env != expected {
                mismatches.push(format!(
                    "the `env` of the Agent payload is `{}`, not `{}`",
                    env, expected
                ));
            }
        }
        mismatches
    }

    /// Returns whether the spans of one side meet the expectation: it selects a span, and every selected span meets
    /// the `meta`, `metrics` and chunk expectations.
    fn is_met_by_side(&self, spans: &HashMap<u64, Span>) -> bool {
        let mut selected = spans.values().filter(|span| self.selects(span)).peekable();
        selected.peek().is_some() && selected.all(|span| self.mismatches(span).is_empty())
    }

    /// Writes the expectation as `service=.., name=.., resource=.., meta.<key> .., metrics.<key> ..`, followed by the
    /// chunk fields as `priority=..`, `dropped_trace=..` and `chunk_tags.<key> ..`, and `env=..`, leaving out what it
    /// doesn't set.
    fn describe(&self) -> String {
        let mut parts = vec![format!("service={}", self.service)];
        if let Some(name) = &self.name {
            parts.push(format!("name={}", name));
        }
        if let Some(resource) = &self.resource {
            parts.push(format!("resource={}", resource));
        }
        for (key, expected) in &self.meta {
            parts.push(format!("meta.{} {}", key, expected.describe()));
        }
        for (key, expected) in &self.metrics {
            parts.push(format!("metrics.{} {}", key, expected.describe()));
        }
        if let Some(priority) = self.priority {
            parts.push(format!("priority={}", priority));
        }
        if let Some(dropped_trace) = self.dropped_trace {
            parts.push(format!("dropped_trace={}", dropped_trace));
        }
        for (key, expected) in &self.chunk_tags {
            parts.push(format!("chunk_tags.{} {}", key, expected.describe()));
        }
        if let Some(env) = &self.env {
            parts.push(format!("env={}", env));
        }
        parts.join(", ")
    }

    /// Says what the spans that the expectation selects hold, to show how close a side came.
    ///
    /// If a span has the service, the name and the resource, it says which `meta` tags, metrics and chunk fields are
    /// wrong, for each such span that holds one wrong. Otherwise it lists the fields that the expectation sets: the
    /// names, the resources, or both as `name/resource` pairs.
    fn describe_held(&self, spans: &HashMap<u64, Span>) -> String {
        let selected = spans.iter().filter(|(_, span)| self.selects(span)).collect::<Vec<_>>();
        if !self.checks_selected_spans() || selected.is_empty() {
            return self.describe_service(spans);
        }

        // List only the spans that fail: a span that meets the entry has nothing to show, and listing it could push the
        // span that fails past `MAX_LISTED`.
        let mut failing = selected
            .iter()
            .map(|(span_id, span)| (**span_id, self.mismatches(span)))
            .filter(|(_, mismatches)| !mismatches.is_empty())
            .collect::<Vec<_>>();
        failing.sort_by_key(|(span_id, _)| *span_id);
        let listed = failing
            .iter()
            .take(MAX_LISTED)
            .map(|(span_id, mismatches)| format!("span {} has {}", span_id, mismatches.join(" and ")))
            .collect::<Vec<_>>();
        format!(
            "{} span(s) have that service, name and resource, and {} hold a field wrong: {}{}",
            selected.len(),
            failing.len(),
            listed.join("; "),
            if failing.len() > MAX_LISTED { "; and more" } else { "" }
        )
    }

    /// Says what the spans of the expected service hold, to show how close a side came.
    ///
    /// It lists the fields that the expectation sets: the names, the resources, or both as `name/resource` pairs.
    fn describe_service(&self, spans: &HashMap<u64, Span>) -> String {
        let (what, label): (&str, fn(&Span) -> String) = match (&self.name, &self.resource) {
            (Some(_), Some(_)) => ("name/resource pairs", |span| {
                format!("{}/{}", span.name(), span.resource())
            }),
            (None, Some(_)) => ("resources", |span| span.resource().to_string()),
            _ => ("names", |span| span.name().to_string()),
        };
        let labels = spans
            .values()
            .filter(|span| span.service() == self.service)
            .map(label)
            .collect::<Vec<_>>();
        if labels.is_empty() {
            return "no span has that service".to_string();
        }

        let distinct = labels.iter().collect::<BTreeSet<_>>();
        let listed = distinct
            .iter()
            .take(MAX_LISTED)
            .map(|label| label.as_str())
            .collect::<Vec<_>>();
        format!(
            "{} span(s) have that service, with the {} {}{}",
            labels.len(),
            what,
            listed.join(", "),
            if distinct.len() > MAX_LISTED { ", and more" } else { "" }
        )
    }
}

/// Returns a line for each tag of `expected` whose value in `actual` leaves it unmet. `kind` names the map of tags in
/// the line.
fn tag_mismatches<'a>(
    kind: &str, expected: &BTreeMap<String, MetaExpectation>, actual: impl Fn(&str) -> Option<&'a str>,
) -> Vec<String> {
    expected
        .iter()
        .filter_map(|(key, expected)| {
            expected
                .mismatch(actual(key))
                .map(|mismatch| format!("`{}.{}` {}", kind, key, mismatch))
        })
        .collect()
}

/// What a span must hold in one `meta` tag, or in one tag of its trace chunk: the whole value, a part that the value
/// must not hold, or no tag at all.
///
/// A case writes a string for a value that the tag must equal, or a map of `equals` and `not_contains`, which can set
/// both, or the map `{absent: true}`. Without `absent`, the tag must be present. Use `not_contains` for a secret that a
/// side must scrub, together with `equals` for the scrubbed value, so that a tag that a side drops fails the expectation
/// instead of passing it. Use `absent` for a tag that a side must not write.
#[derive(Clone, Debug)]
pub enum MetaExpectation {
    /// The tag is present, and its value meets `equals` and `not_contains`, whichever are set.
    Value {
        equals: Option<String>,
        not_contains: Option<String>,
    },

    /// The tag is missing.
    Absent,
}

/// The map form of [`MetaExpectation`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetaChecks {
    #[serde(default)]
    equals: Option<String>,
    #[serde(default)]
    not_contains: Option<String>,
    #[serde(default)]
    absent: bool,
}

impl<'de> Deserialize<'de> for MetaExpectation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = MetaExpectation;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string, or a map of `equals` and `not_contains`, or `absent`")
            }

            fn visit_str<E: de::Error>(self, equals: &str) -> Result<Self::Value, E> {
                Ok(MetaExpectation::Value {
                    equals: Some(equals.to_string()),
                    not_contains: None,
                })
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let MetaChecks {
                    equals,
                    not_contains,
                    absent,
                } = MetaChecks::deserialize(MapAccessDeserializer::new(map))?;
                if absent {
                    if equals.is_some() || not_contains.is_some() {
                        return Err(de::Error::custom(
                            "a `meta` expectation with `absent` takes no `equals` and no `not_contains`: a tag that \
                             must be missing has no value to check",
                        ));
                    }
                    return Ok(MetaExpectation::Absent);
                }
                if equals.is_none() && not_contains.is_none() {
                    return Err(de::Error::custom(
                        "a `meta` expectation needs `equals`, `not_contains` or `absent: true`",
                    ));
                }
                Ok(MetaExpectation::Value { equals, not_contains })
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl MetaExpectation {
    /// Says how `actual` fails the expectation, or returns `None` when it meets it.
    fn mismatch(&self, actual: Option<&str>) -> Option<String> {
        let (equals, not_contains) = match self {
            Self::Absent => return actual.map(|actual| format!("is `{}`, but must be missing", abbreviate(actual))),
            Self::Value { equals, not_contains } => (equals, not_contains),
        };
        let Some(actual) = actual else {
            return Some("is missing".to_string());
        };
        if let Some(equals) = equals.as_deref().filter(|equals| *equals != actual) {
            return Some(format!("is `{}`, not `{}`", abbreviate(actual), abbreviate(equals)));
        }
        if let Some(part) = not_contains.as_deref().filter(|part| actual.contains(part)) {
            return Some(format!("is `{}`, and holds `{}`", abbreviate(actual), abbreviate(part)));
        }
        None
    }

    /// Writes the expectation as `= <value>` or `without <part>`, or both, or as `missing`.
    fn describe(&self) -> String {
        let (equals, not_contains) = match self {
            Self::Absent => return "missing".to_string(),
            Self::Value { equals, not_contains } => (equals, not_contains),
        };
        let mut parts = Vec::new();
        if let Some(equals) = equals {
            parts.push(format!("= {}", abbreviate(equals)));
        }
        if let Some(part) = not_contains {
            parts.push(format!("without {}", abbreviate(part)));
        }
        parts.join(" ")
    }
}

/// What a span must hold in one entry of its `metrics`: an exact number, or no entry at all.
///
/// A case writes a number for a value that the metric must equal, or the map `{absent: true}`. The metric must be
/// present unless it is `absent`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MetricExpectation {
    /// The metric is present and equals the number.
    Equals(f64),

    /// The metric is missing.
    Absent,
}

/// The map form of [`MetricExpectation`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MetricChecks {
    absent: bool,
}

impl<'de> Deserialize<'de> for MetricExpectation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl<'de> de::Visitor<'de> for Visitor {
            type Value = MetricExpectation;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a number, or the map `{absent: true}`")
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(MetricExpectation::Equals(value as f64))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(MetricExpectation::Equals(value as f64))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(MetricExpectation::Equals(value))
            }

            fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                match MetricChecks::deserialize(MapAccessDeserializer::new(map))? {
                    MetricChecks { absent: true } => Ok(MetricExpectation::Absent),
                    MetricChecks { absent: false } => Err(de::Error::custom(
                        "a `metrics` expectation that is a map must set `absent: true`: write a number to expect a value",
                    )),
                }
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

impl MetricExpectation {
    /// Says how `actual` fails the expectation, or returns `None` when it meets it.
    fn mismatch(&self, actual: Option<f64>) -> Option<String> {
        match (self, actual) {
            (Self::Absent, None) => None,
            (Self::Absent, Some(actual)) => Some(format!("is `{}`, but must be missing", actual)),
            (Self::Equals(_), None) => Some("is missing".to_string()),
            (Self::Equals(equals), Some(actual)) => {
                (actual != *equals).then(|| format!("is `{}`, not `{}`", actual, equals))
            }
        }
    }

    /// Writes the expectation as `= <value>` or `missing`.
    fn describe(&self) -> String {
        match self {
            Self::Equals(equals) => format!("= {}", equals),
            Self::Absent => "missing".to_string(),
        }
    }
}

/// What each side must hold of logs. The `records` field of the `logs` section of a `compare` step sets it.
#[derive(Clone, Debug, Default)]
pub struct LogsExpectations {
    /// Logs that each side must hold, one entry for each. One log of the side must meet every field of an entry. An
    /// entry that sets `side` holds only that side, and fails when the other side meets it.
    pub records: Vec<ExpectedLog>,
}

impl LogsExpectations {
    /// Checks both sides.
    ///
    /// # Errors
    ///
    /// If a side leaves an expectation unmet, an error is returned with one line of details for each unmet
    /// expectation. Each line names the side.
    pub fn check(&self, baseline: &[&Log], comparison: &[&Log]) -> Result<(), (GenericError, Vec<String>)> {
        require_met(self.unmet(BASELINE, baseline), self.unmet(COMPARISON, comparison))
    }

    /// Returns a line for each expectation that the logs of `side` leave unmet.
    fn unmet(&self, side: &str, logs: &[&Log]) -> Vec<String> {
        if self.records.is_empty() {
            return Vec::new();
        }

        let views = logs.iter().map(|log| log.semantic_view()).collect::<Vec<_>>();
        let mut unmet = Vec::new();
        for (idx, expected) in self.records.iter().enumerate() {
            let met = expected.is_met_by_side(logs, &views);
            if expected.applies_to(side) {
                if !met {
                    unmet.push(format!(
                        "The {} does not meet `records[{}]` ({}): {}.",
                        side,
                        idx,
                        expected.describe(),
                        expected.describe_held(logs, &views)
                    ));
                }
            } else if met {
                // As for `spans`: when the other side meets the entry, `side` no longer separates the sides. This
                // side's check doesn't know whether the named side meets it too, so the advice is conditional.
                unmet.push(format!(
                    "The {} meets `records[{}]` ({}), but the entry is `side: {}`. If both sides meet it, drop \
                     `side`, so that the entry holds both sides.",
                    side,
                    idx,
                    expected.describe(),
                    expected.side_name()
                ));
            }
        }
        unmet
    }
}

/// A log that a side must hold, by the fields that select it, the fields and the tags that it must have, and the fields
/// and the tag keys that it must not have.
///
/// `select` and `fields` match the fields of the semantic view of the log (see `stele::Log::semantic_view`): the
/// envelope fields, the other top-level keys, and the content properties. A value must equal the value of the field.
/// `tags` must all be in the `ddtags` of the log, which may hold more. A side meets the entry when one log that `select`
/// selects has every field of `fields` and every tag of `tags`. Without `select`, every log is selected.
///
/// `absent_fields` and `absent_tag_keys` apply to every log that meets the rest of the entry, not to one log: none of
/// them may have a field of `absent_fields`, or a tag whose key is in `absent_tag_keys`. A key is the part of a tag
/// before the first colon.
///
/// `select` and `fields` differ only in the failure message: it lists the selected logs and the fields and tags that
/// each one holds wrong.
///
/// An entry applies to both sides, unless it sets `side`, as an entry of `spans` does (see [`ExpectedSpan`]).
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "ExpectedLogFields")]
pub struct ExpectedLog {
    select: BTreeMap<String, Value>,
    fields: BTreeMap<String, Value>,
    tags: Vec<String>,
    side: Option<Side>,
    absent_fields: Vec<String>,
    absent_tag_keys: Vec<String>,
}

/// The fields of [`ExpectedLog`], as a case writes them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExpectedLogFields {
    #[serde(default)]
    select: BTreeMap<String, Value>,
    #[serde(default)]
    fields: BTreeMap<String, Value>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    side: Option<Side>,
    #[serde(default)]
    absent_fields: Vec<String>,
    #[serde(default)]
    absent_tag_keys: Vec<String>,
}

impl TryFrom<ExpectedLogFields> for ExpectedLog {
    type Error = String;

    fn try_from(fields: ExpectedLogFields) -> Result<Self, Self::Error> {
        let ExpectedLogFields {
            select,
            fields,
            tags,
            side,
            mut absent_fields,
            mut absent_tag_keys,
        } = fields;
        if select.is_empty() && fields.is_empty() && tags.is_empty() {
            return Err("a log of `records` needs `select`, `fields` or `tags`: any log would meet it".to_string());
        }
        for field in &absent_fields {
            if select.contains_key(field) || fields.contains_key(field) {
                return Err(format!(
                    "`absent_fields` holds `{}`, but `select` or `fields` expects it: no log can meet both",
                    field
                ));
            }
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
                    "`absent_tag_keys` holds `{}`, but `tags` expects `{}`: no log can meet both",
                    key, tag
                ));
            }
        }
        absent_fields.sort_unstable();
        absent_fields.dedup();
        absent_tag_keys.sort_unstable();
        absent_tag_keys.dedup();

        Ok(Self {
            select,
            fields,
            tags,
            side,
            absent_fields,
            absent_tag_keys,
        })
    }
}

impl ExpectedLog {
    /// Returns the name of the side that the entry is for, or `both` if it sets none.
    fn side_name(&self) -> &'static str {
        Side::name_of(self.side)
    }

    /// Returns whether the entry applies to the side named `side`.
    fn applies_to(&self, side: &str) -> bool {
        Side::includes(self.side, side)
    }

    /// Fills in the references of every string in `select` and `fields`, however deep, and of `tags`, with `fill`.
    ///
    /// # Errors
    ///
    /// If `fill` fails for a text, its error is returned.
    pub fn fill<E>(&mut self, mut fill: impl FnMut(&str) -> Result<String, E>) -> Result<(), E> {
        for value in self.select.values_mut().chain(self.fields.values_mut()) {
            fill_strings(value, &mut fill)?;
        }
        for tag in &mut self.tags {
            *tag = fill(tag)?;
        }
        Ok(())
    }

    /// Returns whether the semantic view of a log has every field of `select`.
    fn selects(&self, view: &BTreeMap<String, Value>) -> bool {
        self.select.iter().all(|(key, value)| view.get(key) == Some(value))
    }

    /// Returns a line for each field of `fields`, and one for the tags of `tags`, that the log leaves unmet.
    fn mismatches(&self, log: &Log, view: &BTreeMap<String, Value>) -> Vec<String> {
        let mut mismatches = self
            .fields
            .iter()
            .filter_map(|(key, expected)| match view.get(key) {
                None => Some(format!("`{}` missing", key)),
                Some(actual) if actual != expected => Some(format!(
                    "`{}` = {}, not {}",
                    key,
                    abbreviate(&actual.to_string()),
                    abbreviate(&expected.to_string())
                )),
                Some(_) => None,
            })
            .collect::<Vec<_>>();

        let missing = self
            .tags
            .iter()
            .filter(|tag| !log.ddtags().contains(*tag))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            let held = log.ddtags().iter().map(String::as_str).collect::<Vec<_>>();
            mismatches.push(format!(
                "no tags [{}] among the tags [{}]",
                missing.join(", "),
                abbreviate(&held.join(", "))
            ));
        }
        mismatches
    }

    /// Returns a line for each field of `absent_fields`, and one for the tags with a key of `absent_tag_keys`, that the
    /// log holds.
    fn present(&self, log: &Log, view: &BTreeMap<String, Value>) -> Vec<String> {
        let mut present = self
            .absent_fields
            .iter()
            .filter_map(|key| {
                view.get(key)
                    .map(|value| format!("`{}` = {}", key, abbreviate(&value.to_string())))
            })
            .collect::<Vec<_>>();

        let tags = log
            .ddtags()
            .iter()
            .filter(|tag| self.absent_tag_keys.iter().any(|key| key == tag_key(tag)))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !tags.is_empty() {
            present.push(format!("the tags [{}]", abbreviate(&tags.join(", "))));
        }
        present
    }

    /// Returns the index of each log that is selected and meets `fields` and `tags`, with what it holds of
    /// `absent_fields` and `absent_tag_keys`. `views` holds the semantic view of each log of `logs`, in the same order.
    fn meeting(&self, logs: &[&Log], views: &[BTreeMap<String, Value>]) -> Vec<(usize, Vec<String>)> {
        logs.iter()
            .zip(views)
            .enumerate()
            .filter(|(_, (log, view))| self.selects(view) && self.mismatches(log, view).is_empty())
            .map(|(idx, (log, view))| (idx, self.present(log, view)))
            .collect()
    }

    /// Returns whether one log of a side is selected and meets `fields` and `tags`, and no such log holds a field of
    /// `absent_fields` or a tag key of `absent_tag_keys`. `views` holds the semantic view of each log of `logs`, in the
    /// same order.
    fn is_met_by_side(&self, logs: &[&Log], views: &[BTreeMap<String, Value>]) -> bool {
        if self.absent_fields.is_empty() && self.absent_tag_keys.is_empty() {
            return logs
                .iter()
                .zip(views)
                .any(|(log, view)| self.selects(view) && self.mismatches(log, view).is_empty());
        }
        let meeting = self.meeting(logs, views);
        !meeting.is_empty() && meeting.iter().all(|(_, present)| present.is_empty())
    }

    /// Writes the entry as `select.<key> = .., <key> = .., tags=[..]`, leaving out what it doesn't set.
    fn describe(&self) -> String {
        let mut parts = Vec::new();
        for (key, value) in &self.select {
            parts.push(format!("select.{} = {}", key, abbreviate(&value.to_string())));
        }
        for (key, value) in &self.fields {
            parts.push(format!("{} = {}", key, abbreviate(&value.to_string())));
        }
        if !self.tags.is_empty() {
            parts.push(format!("tags=[{}]", self.tags.join(", ")));
        }
        if !self.absent_fields.is_empty() {
            parts.push(format!("absent_fields=[{}]", self.absent_fields.join(", ")));
        }
        if !self.absent_tag_keys.is_empty() {
            parts.push(format!("absent_tag_keys=[{}]", self.absent_tag_keys.join(", ")));
        }
        parts.join(", ")
    }

    /// Says what the logs that the entry selects hold, to show how close a side came.
    fn describe_held(&self, logs: &[&Log], views: &[BTreeMap<String, Value>]) -> String {
        let holding = self
            .meeting(logs, views)
            .into_iter()
            .filter(|(_, present)| !present.is_empty())
            .collect::<Vec<_>>();
        if !holding.is_empty() {
            let listed = holding
                .iter()
                .take(MAX_LISTED)
                .map(|(idx, present)| format!("log #{} has {}", idx, present.join(" and ")))
                .collect::<Vec<_>>();
            return format!(
                "{} log(s) meet the rest of the entry but hold what it forbids: {}{}",
                holding.len(),
                listed.join("; "),
                if holding.len() > MAX_LISTED { "; and more" } else { "" }
            );
        }

        let failing = logs
            .iter()
            .zip(views)
            .enumerate()
            .filter(|(_, (_, view))| self.selects(view))
            .map(|(idx, (log, view))| (idx, self.mismatches(log, view)))
            .collect::<Vec<_>>();
        if failing.is_empty() {
            return format!("none of its {} logs has the fields of `select`", logs.len());
        }

        let listed = failing
            .iter()
            .take(MAX_LISTED)
            .map(|(idx, mismatches)| format!("log #{} has {}", idx, mismatches.join(" and ")))
            .collect::<Vec<_>>();
        format!(
            "{} log(s) have the fields of `select`: {}{}",
            failing.len(),
            listed.join("; "),
            if failing.len() > MAX_LISTED { "; and more" } else { "" }
        )
    }
}

/// Fills in the references of every string in `value`, however deep, with `fill`.
fn fill_strings<E>(value: &mut Value, fill: &mut impl FnMut(&str) -> Result<String, E>) -> Result<(), E> {
    match value {
        Value::String(text) => *text = fill(text)?,
        Value::Array(values) => values.iter_mut().try_for_each(|value| fill_strings(value, fill))?,
        Value::Object(values) => values.values_mut().try_for_each(|value| fill_strings(value, fill))?,
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    Ok(())
}

/// Cuts a tag value to the length that a line of an unmet expectation shows, and writes its line breaks as `\n`, so that
/// the value stays on one line.
fn abbreviate(value: &str) -> String {
    let value = value.replace('\n', "\\n");
    match value.char_indices().nth(MAX_SHOWN_CHARS) {
        Some((end, _)) => format!("{}...", &value[..end]),
        None => value,
    }
}

/// Says why no series meets `criteria`. For criteria with a name, it says that no series has the name, or why the series
/// with the name fail. For criteria without one, it lists the tags that the series hold with the key of each expected
/// tag, so that a wrong value shows.
fn describe_held(criteria: &MetricCriteria, series: &NormalizedMetrics) -> String {
    let Some(name) = criteria.name() else {
        return describe_keys(criteria, series);
    };
    let named = series
        .metrics()
        .iter()
        .filter(|metric| metric.context().name() == name)
        .collect::<Vec<_>>();
    if named.is_empty() {
        return "no series has that name".to_string();
    }

    let failures = named
        .iter()
        .take(MAX_LISTED)
        .map(|metric| {
            let failure = criteria
                .mismatch(metric)
                .map(|mismatch| criteria.describe_mismatch(mismatch, metric))
                .unwrap_or_default();
            format!("{} ({}) fails {}", metric.context(), metric.value_type(), failure)
        })
        .collect::<Vec<_>>();
    format!(
        "{} series have that name: {}{}",
        named.len(),
        failures.join("; "),
        if named.len() > MAX_LISTED { "; and more" } else { "" }
    )
}

/// Lists, for each expected tag of `criteria`, the tags of `series` with the same key.
fn describe_keys(criteria: &MetricCriteria, series: &NormalizedMetrics) -> String {
    let keys = criteria.tags().iter().map(|tag| tag_key(tag)).collect::<BTreeSet<_>>();
    let candidates = criteria.candidates(series).collect::<Vec<_>>();
    let described = keys
        .iter()
        .map(|key| {
            let held = candidates
                .iter()
                .flat_map(|metric| metric.context().tags())
                .filter(|tag| tag_key(tag) == *key)
                .map(|tag| abbreviate(tag))
                .collect::<BTreeSet<_>>();
            if held.is_empty() {
                return format!(
                    "none of the {} series has a tag with the key '{}'",
                    candidates.len(),
                    key
                );
            }
            let listed = held.iter().take(MAX_LISTED).map(String::as_str).collect::<Vec<_>>();
            format!(
                "the {} series hold {} tag(s) with the key '{}': {}{}",
                candidates.len(),
                held.len(),
                key,
                listed.join(", "),
                if held.len() > MAX_LISTED { ", and more" } else { "" }
            )
        })
        .collect::<Vec<_>>();
    described.join("; ")
}

/// Passes when neither side leaves an expectation unmet.
///
/// # Errors
///
/// If a side leaves an expectation unmet, an error is returned with the lines of both sides as its details.
pub(super) fn require_met(baseline: Vec<String>, comparison: Vec<String>) -> Result<(), (GenericError, Vec<String>)> {
    if baseline.is_empty() && comparison.is_empty() {
        return Ok(());
    }

    let summary = format!(
        "Expectations are unmet: {} on the baseline and {} on the comparison.",
        baseline.len(),
        comparison.len()
    );
    error!("{}", summary);
    let details = baseline.into_iter().chain(comparison).collect::<Vec<_>>();
    for line in &details {
        error!("{}", line);
    }

    Err((generic_error!("{}", summary), details))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_log_of_records_fills_the_strings_of_select_fields_and_tags() {
        let mut expected: ExpectedLog = serde_saphyr::from_str(
            "{select: {fixture_id: 'f-{{ x }}', count: 3}, fields: {id: '{{ x }}', ids: ['{{ x }}', {a: '{{ x }}'}]}, \
             tags: ['id:{{ x }}']}",
        )
        .unwrap();
        expected
            .fill(|text| Ok::<_, ()>(text.replace("{{ x }}", "filled")))
            .unwrap();

        assert_eq!(expected.select["fixture_id"], json!("f-filled"));
        assert_eq!(expected.select["count"], json!(3));
        assert_eq!(expected.fields["id"], json!("filled"));
        assert_eq!(expected.fields["ids"], json!(["filled", {"a": "filled"}]));
        assert_eq!(expected.tags, vec!["id:filled".to_string()]);
    }
}
