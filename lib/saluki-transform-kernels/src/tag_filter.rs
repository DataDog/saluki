//! Pure metric tag filterlist and tag value allowlist kernel.
//!
//! Removes, retains, or replaces tags on counter and sketch-backed metrics based on per-metric whole-tag rules and
//! per-prefix tag value allowlists.
//!
//! # Normalization
//!
//! The intake normalizes metric names and tags on ingest, and users write rules against the normalized form they see
//! in Datadog. Rules therefore match normalized names: a whole-tag rule's metric name is compared after metric-name
//! normalization, and the tag keys of both kinds of rule are compared after tag-key normalization (see `SPEC.md` in
//! the `datadog-agent-tag-normalization` crate). Configured strings are normalized once, when the rules are compiled,
//! and incoming names are normalized only for comparison. Tags that are kept are still sent verbatim, and tag values
//! are still matched exactly.

use std::collections::hash_map::Entry;

use datadog_agent_tag_normalization::{can_have_value, rule_key, tag_key, TagBuf};
use saluki_common::collections::{FastHashMap, FastHashSet};
use saluki_core::data_model::{
    event::metric::{
        context::{Context, TagSetMutViewState},
        Metric, MetricValues,
    },
    tags::{BorrowedTag, Tag},
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::metric_name::{self, NameBuf};

/// One whole-tag filter entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MetricTagFilterEntry {
    /// Metric name the entry applies to, compared after metric-name normalization. An entry with an empty name is
    /// ignored.
    pub metric_name: String,

    /// Whether the listed tags are kept or removed.
    pub action: FilterAction,

    /// Tag keys the action applies to, compared after tag-key normalization.
    pub tags: Vec<String>,
}

/// Whether a whole-tag filter entry keeps or removes its tags.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FilterAction {
    /// Keep only the listed tags.
    Include,

    /// Remove the listed tags.
    Exclude,
}

/// One tag value allowlist entry.
///
/// The tag name is compared after tag-key normalization. Value matching is exact and case-sensitive, including any
/// whitespace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MetricTagValueAllowlistEntry {
    /// Metric-name prefix the entry applies to.
    pub metric_prefix: String,

    /// Tag key whose values are constrained, compared after tag-key normalization. Bare tags have no value and are
    /// unchanged.
    pub tag_name: String,

    /// Tag values retained unchanged. An empty list treats every key/value tag as a mismatch.
    pub values: Vec<String>,

    /// Action applied when a tag value is absent from `values`.
    pub on_miss: TagValueMismatchAction,

    /// Replacement value used when `on_miss` is [`TagValueMismatchAction::Replace`], emitted as configured after the
    /// normalized tag name.
    pub replacement: String,
}

/// Action applied when a tag value is absent from its allowlist.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TagValueMismatchAction {
    /// Removes the tag.
    Remove,

    /// Replaces the tag value with the entry's replacement.
    Replace,
}

#[derive(Clone, Eq, PartialEq)]
enum CompiledMismatchAction {
    Remove,
    Replace(Tag),
}

#[derive(Clone)]
struct CompiledTagValueAllowlist {
    allowed_values: FastHashSet<String>,
    on_miss: CompiledMismatchAction,
}

#[derive(Clone)]
struct CompiledKeyFilter {
    is_exclude: bool,
    tag_names: FastHashSet<String>,
}

#[derive(Clone)]
struct CompiledValuePrefixFilter {
    metric_prefix: String,
    value_allowlists: FastHashMap<String, CompiledTagValueAllowlist>,
}

/// Compiled per-prefix tag value allowlist table, reusable across whole-tag filter reloads.
#[derive(Clone, Default)]
pub struct CompiledValuePrefixFilters(Vec<CompiledValuePrefixFilter>);

impl CompiledValuePrefixFilters {
    /// Compiles static value allowlist entries once for reuse across whole-tag updates.
    pub fn compile(entries: &[MetricTagValueAllowlistEntry]) -> Self {
        let mut filters = CompiledFilters::default();
        add_value_allowlists(&mut filters, entries);
        filters.value_prefix_filters
    }

    fn sort(&mut self) {
        self.0.sort_by(|a, b| a.metric_prefix.cmp(&b.metric_prefix));
    }

    fn get(&self, metric_name: &str) -> Option<&CompiledValuePrefixFilter> {
        let idx = self
            .0
            .partition_point(|filter| filter.metric_prefix.as_str() <= metric_name);
        let candidate = idx.checked_sub(1).and_then(|i| self.0.get(i))?;
        metric_name
            .starts_with(candidate.metric_prefix.as_str())
            .then_some(candidate)
    }

    /// Returns the total number of compiled tag value allowlist rules.
    pub fn rule_count(&self) -> usize {
        self.0.iter().map(|filter| filter.value_allowlists.len()).sum()
    }
}

/// Compiled metric tag filter table holding both whole-tag rules and per-prefix value allowlists.
#[derive(Clone, Default)]
pub struct CompiledFilters {
    key_filters: FastHashMap<String, CompiledKeyFilter>,
    value_prefix_filters: CompiledValuePrefixFilters,
}

impl CompiledFilters {
    /// Returns the total number of configured rules (whole-tag metric rules plus value allowlist rules).
    pub fn rule_count(&self) -> usize {
        self.key_filters.len() + self.value_prefix_filters.rule_count()
    }

    /// Returns `true` when no rules are configured.
    pub fn is_empty(&self) -> bool {
        self.rule_count() == 0
    }

    /// Returns the number of compiled whole-tag metric rules.
    pub fn key_filter_count(&self) -> usize {
        self.key_filters.len()
    }

    /// Returns `true` when a whole-tag filter rule is registered for `metric_name`.
    pub fn has_key_filter(&self, metric_name: &str) -> bool {
        self.key_filters.contains_key(metric_name)
    }

    /// Returns `(is_exclude, tag_names)` for a compiled whole-tag filter rule by its normalized metric name.
    pub fn key_filter_entry(&self, metric_name: &str) -> Option<(bool, &FastHashSet<String>)> {
        self.key_filters
            .get(metric_name)
            .map(|filter| (filter.is_exclude, &filter.tag_names))
    }

    /// Returns the compiled value-prefix filters for reuse across whole-tag updates.
    pub fn value_prefix_filters(&self) -> &CompiledValuePrefixFilters {
        &self.value_prefix_filters
    }

    /// Returns the whole-tag rule for `metric_name`, compared in the form Datadog stores metric names in.
    fn key_filter(&self, metric_name: &str) -> Option<&CompiledKeyFilter> {
        if self.key_filters.is_empty() {
            return None;
        }
        if metric_name::is_normalized(metric_name) {
            return self.key_filters.get(metric_name);
        }

        let mut buf = NameBuf::new();
        self.key_filters.get(normalize_metric_name(&mut buf, metric_name)?)
    }

    /// Returns the compiled rules that apply to `metric_name`, or `None` if no rule matches.
    pub fn matching(&self, metric_name: &str) -> Option<MatchingFilters<'_>> {
        let key_filter = self.key_filter(metric_name);
        let value_filter = self.value_prefix_filters.get(metric_name);
        (key_filter.is_some() || value_filter.is_some()).then_some(MatchingFilters {
            key_filter,
            value_filter,
        })
    }
}

/// Borrowed filter rules matching one metric name, ready to apply without repeating the rule lookup.
pub struct MatchingFilters<'a> {
    key_filter: Option<&'a CompiledKeyFilter>,
    value_filter: Option<&'a CompiledValuePrefixFilter>,
}

impl MatchingFilters<'_> {
    /// Applies the matching rules to `metric` and returns the number of distinct tags that it removed or replaced.
    ///
    /// A tag counts once, even if both the metric tags and the origin tags hold it, or if the origin tags repeat it. The
    /// context is the same in each case, so the count must be the same too.
    pub fn apply(&self, metric: &mut Metric, state: &mut TagSetMutViewState) -> usize {
        let mut key_buf = TagBuf::new();
        let mut tag_replacements = Vec::new();
        let mut origin_tag_replacements = Vec::new();
        let mut removed_tags = FastHashSet::<Box<str>>::default();
        let mut tag_set_view = metric.context_mut().tags_mut_view(state);
        tag_set_view.retain_tags(|tag| {
            let keep = filter_tag(
                tag,
                self.key_filter,
                self.value_filter,
                &mut key_buf,
                &mut tag_replacements,
            );
            if !keep {
                removed_tags.insert(tag.into());
            }
            keep
        });
        tag_set_view.retain_origin_tags(|tag| {
            let keep = filter_tag(
                tag,
                self.key_filter,
                self.value_filter,
                &mut key_buf,
                &mut origin_tag_replacements,
            );
            if !keep {
                removed_tags.insert(tag.into());
            }
            keep
        });
        tag_set_view.finish();

        if !tag_replacements.is_empty() || !origin_tag_replacements.is_empty() {
            metric.context_mut().with_tag_sets_mut(|tags, origin_tags| {
                for replacement in tag_replacements {
                    tags.insert_tag(replacement);
                }
                for replacement in origin_tag_replacements {
                    origin_tags.insert_tag(replacement);
                }
            });
        }

        removed_tags.len()
    }
}

/// Normalizes `name` into `buf`, returning `None` if the intake never stores it. See [`metric_name::normalize_into`].
fn normalize_metric_name<'buf>(buf: &'buf mut NameBuf, name: &str) -> Option<&'buf str> {
    let normalized = metric_name::normalize_into(buf, name)?;
    Some(simdutf8::basic::from_utf8(normalized).expect("normalized metric names are ASCII"))
}

/// Outcome of attempting to apply tag filter rules to a metric.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilterMetricTagsOutcome {
    /// No rule existed for the metric name.
    RuleMiss,
    /// A rule existed, but applying it did not change any tags.
    NoChange,
    /// A rule existed and modified one or more tags.
    Modified {
        /// Total number of instrumented and origin tags removed or replaced.
        removed_tags: usize,
    },
}

/// Returns whether `metric` is eligible for tag filtering (counters and sketch-backed metrics).
#[inline]
pub fn is_tag_filter_eligible(metric: &Metric) -> bool {
    metric.values().is_sketch() || matches!(metric.values(), MetricValues::Counter(_))
}

/// Compiles whole-tag filter entries into an O(1) lookup table.
///
/// Metric names and tag keys are normalized first. An entry whose metric name the intake never stores, and a tag key
/// no stored tag can have, can't match anything, so each is dropped with a warning.
///
/// Merge rules, applied to entries whose normalized metric names are equal:
/// - Same metric name + same action -> union of tag key sets.
/// - Same metric name + conflicting actions -> `Exclude` wins, with a warning.
pub fn compile_filters(entries: &[MetricTagFilterEntry]) -> CompiledFilters {
    let mut filters = CompiledFilters::default();
    let mut name_buf = NameBuf::new();
    // For each normalized metric name, the first configured name and whether any entry listed tags. Only used for
    // warnings.
    let mut sources: FastHashMap<String, (String, bool)> = FastHashMap::default();

    for entry in entries {
        if entry.metric_name.is_empty() {
            continue;
        }

        let Some(metric_name) = normalize_metric_name(&mut name_buf, &entry.metric_name) else {
            warn!(
                setting = "metric_tag_filterlist",
                metric_name = %entry.metric_name,
                "Dropping entry because Datadog never stores its metric name."
            );
            continue;
        };
        let metric_name = metric_name.to_string();

        let is_exclude = entry.action == FilterAction::Exclude;
        let mut tag_set = FastHashSet::default();
        tag_set.reserve(entry.tags.len());
        for tag in &entry.tags {
            match rule_key(tag) {
                Some(key) => {
                    tag_set.insert(key);
                }
                None => warn!(
                    setting = "metric_tag_filterlist",
                    metric_name = %entry.metric_name,
                    %tag,
                    "Ignoring tag key containing ':'. List the tag key only, without a value."
                ),
            }
        }

        let source = sources
            .entry(metric_name.clone())
            .or_insert_with(|| (entry.metric_name.clone(), false));
        source.1 |= !entry.tags.is_empty();

        match filters.key_filters.entry(metric_name) {
            Entry::Vacant(vacant) => {
                vacant.insert(CompiledKeyFilter {
                    is_exclude,
                    tag_names: tag_set,
                });
            }
            Entry::Occupied(mut occupied) => {
                if occupied.get().is_exclude == is_exclude {
                    occupied.get_mut().tag_names.extend(tag_set);
                    continue;
                }
                warn!(
                    setting = "metric_tag_filterlist",
                    metric_name = %occupied.key(),
                    first_entry = %source.0,
                    conflicting_entry = %entry.metric_name,
                    "Entries for the same metric configure both include and exclude. Keeping only the exclude entries."
                );
                if is_exclude {
                    *occupied.get_mut() = CompiledKeyFilter {
                        is_exclude,
                        tag_names: tag_set,
                    };
                }
            }
        }
    }

    for (metric_name, filter) in &filters.key_filters {
        if !filter.is_exclude && filter.tag_names.is_empty() && sources[metric_name].1 {
            warn!(
                setting = "metric_tag_filterlist",
                metric_name = %sources[metric_name].0,
                "Include rule has no usable tag keys left, so it removes every tag."
            );
        }
    }

    filters
}

/// Adds value allowlist entries to a compiled filter table.
///
/// Rules are keyed by the normalized form of their tag names. The configuration boundary validates the configured
/// strings, so each metric matches at most one prefix. A rule whose tag name no stored tag with a value can have, or
/// whose tag name normalizes to the same key as an earlier rule for the same prefix, is dropped with a warning, as
/// `metric_tag_filterlist` does with entries that can't match.
///
/// Unlike whole-tag rule names, metric prefixes are not normalized: they are compared exactly with the metric name as
/// ADP sees it. This keeps prefix matching and its overlap validation simple for this experimental setting.
pub fn add_value_allowlists(filters: &mut CompiledFilters, entries: &[MetricTagValueAllowlistEntry]) {
    for entry in entries {
        let tag_key = rule_key(&entry.tag_name)
            .expect("the configuration boundary rejects value allow-list tag names containing ':'");
        if !can_have_value(&tag_key) {
            warn!(
                setting = "metric_tag_value_allowlist",
                metric_prefix = %entry.metric_prefix,
                tag_name = %entry.tag_name,
                "Ignoring rule because its tag name is too long for Datadog to store a tag with that name and a value."
            );
            continue;
        }

        let on_miss = match entry.on_miss {
            TagValueMismatchAction::Remove => CompiledMismatchAction::Remove,
            TagValueMismatchAction::Replace => {
                CompiledMismatchAction::Replace(Tag::from(format!("{}:{}", tag_key, entry.replacement)))
            }
        };

        let mut allowed_values = FastHashSet::default();
        allowed_values.reserve(entry.values.len());
        allowed_values.extend(entry.values.iter().cloned());

        let allowlist = CompiledTagValueAllowlist {
            allowed_values,
            on_miss,
        };

        if let Some(filter) = filters
            .value_prefix_filters
            .0
            .iter_mut()
            .find(|filter| filter.metric_prefix == entry.metric_prefix)
        {
            match filter.value_allowlists.entry(tag_key) {
                Entry::Vacant(vacant) => {
                    vacant.insert(allowlist);
                }
                Entry::Occupied(occupied) => warn!(
                    setting = "metric_tag_value_allowlist",
                    metric_prefix = %entry.metric_prefix,
                    tag_name = %entry.tag_name,
                    normalized_tag_name = %occupied.key(),
                    "Ignoring rule because its tag name normalizes to the same tag key as an earlier rule for this \
                     prefix."
                ),
            }
        } else {
            let mut value_allowlists = FastHashMap::default();
            value_allowlists.insert(tag_key, allowlist);
            filters.value_prefix_filters.0.push(CompiledValuePrefixFilter {
                metric_prefix: entry.metric_prefix.clone(),
                value_allowlists,
            });
        }
    }

    filters.value_prefix_filters.sort();
}

/// Compiles whole-tag entries and attaches compiled value allowlist filters.
pub fn compile_filters_with_values(
    entries: &[MetricTagFilterEntry], value_prefix_filters: CompiledValuePrefixFilters,
) -> CompiledFilters {
    let mut filters = compile_filters(entries);
    filters.value_prefix_filters = value_prefix_filters;
    filters
}

/// Compiles both whole-tag entries and value allowlist entries in one call.
pub fn compile_all_filters(
    entries: &[MetricTagFilterEntry], value_allowlists: &[MetricTagValueAllowlistEntry],
) -> CompiledFilters {
    let mut filters = compile_filters(entries);
    add_value_allowlists(&mut filters, value_allowlists);
    filters
}

#[inline]
fn filter_tag(
    tag: &str, key_filter: Option<&CompiledKeyFilter>, value_filter: Option<&CompiledValuePrefixFilter>,
    key_buf: &mut TagBuf, replacements: &mut Vec<Tag>,
) -> bool {
    let key = tag_key(tag, key_buf);

    if let Some(key_filter) = key_filter {
        if key_filter.is_exclude == key_filter.tag_names.contains(key.key) {
            return false;
        }
    }

    // A raw tag whose `:` falls past the intake's length limit is stored as a bare tag, so it has no value here either.
    if !key.has_value {
        return true;
    }
    let Some(allowlist) = value_filter.and_then(|filter| filter.value_allowlists.get(key.key)) else {
        return true;
    };

    let Some(value) = BorrowedTag::from(tag).value() else {
        return true;
    };
    if allowlist.allowed_values.contains(value) {
        return true;
    }

    match &allowlist.on_miss {
        CompiledMismatchAction::Remove => false,
        CompiledMismatchAction::Replace(replacement) if replacement.as_str() == tag => true,
        CompiledMismatchAction::Replace(replacement) => {
            replacements.push(replacement.clone());
            false
        }
    }
}

/// Filters the tags of `metric` according to `filters`.
///
/// Callers apply this function only to counters and sketch-backed metrics (see [`is_tag_filter_eligible`]).
/// If no rule applies or no tags change, the metric context is left untouched without allocating.
#[inline]
pub fn filter_metric_tags(
    metric: &mut Metric, state: &mut TagSetMutViewState, filters: &CompiledFilters,
) -> FilterMetricTagsOutcome {
    let Some(matched) = filters.matching(metric.context().name()) else {
        return FilterMetricTagsOutcome::RuleMiss;
    };
    match matched.apply(metric, state) {
        0 => FilterMetricTagsOutcome::NoChange,
        removed_tags => FilterMetricTagsOutcome::Modified { removed_tags },
    }
}

/// Default upper bound on cached original-to-filtered context mappings inside [`TagFilterKernel`].
pub const DEFAULT_CONTEXT_CACHE_CAPACITY: usize = 100_000;

/// Per-batch cache counters collected by [`TagFilterKernel`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TagFilterCacheStats {
    /// Number of lookups served from the per-context cache.
    pub hits: u64,

    /// Number of lookups that missed the per-context cache and evaluated rules.
    pub misses: u64,

    /// Number of cached entries cleared when the cache hit its capacity bound.
    pub evictions: u64,
}

/// Pure synchronous kernel holding compiled tag filter rules, scratch view state, and a bounded per-context cache.
#[derive(Default)]
pub struct TagFilterKernel {
    filters: CompiledFilters,
    view_state: TagSetMutViewState,
    context_cache: FastHashMap<Context, Option<(Context, usize)>>,
    context_cache_capacity: usize,
    cache_stats: TagFilterCacheStats,
}

impl TagFilterKernel {
    /// Returns the per-entry memory footprint of the internal per-context cache.
    pub const fn cache_entry_size_bytes() -> usize {
        std::mem::size_of::<Context>() + std::mem::size_of::<Option<(Context, usize)>>()
    }

    /// Creates a new `TagFilterKernel` from whole-tag entries and value allowlist entries.
    pub fn new(entries: &[MetricTagFilterEntry], value_allowlists: &[MetricTagValueAllowlistEntry]) -> Self {
        let filters = compile_all_filters(entries, value_allowlists);
        let context_cache_capacity = if filters.is_empty() {
            0
        } else {
            DEFAULT_CONTEXT_CACHE_CAPACITY
        };
        Self {
            filters,
            view_state: TagSetMutViewState::default(),
            context_cache: FastHashMap::default(),
            context_cache_capacity,
            cache_stats: TagFilterCacheStats::default(),
        }
    }

    /// Returns `true` when no rules are configured.
    pub fn is_noop(&self) -> bool {
        self.filters.is_empty()
    }

    /// Returns the total number of compiled whole-tag and tag-value rules.
    pub fn rule_count(&self) -> usize {
        self.filters.rule_count()
    }

    /// Returns a reference to the compiled filter tables.
    pub fn filters(&self) -> &CompiledFilters {
        &self.filters
    }

    /// Drains and returns accumulated per-context cache statistics since the last call.
    pub fn take_cache_stats(&mut self) -> TagFilterCacheStats {
        std::mem::take(&mut self.cache_stats)
    }

    /// Applies the compiled tag filter rules to `metric` if its type is eligible.
    pub fn apply(&mut self, metric: &mut Metric) -> FilterMetricTagsOutcome {
        if !is_tag_filter_eligible(metric) {
            return FilterMetricTagsOutcome::RuleMiss;
        }

        if let Some(cached) = self.context_cache.get(metric.context()) {
            self.cache_stats.hits += 1;
            return match cached {
                None => FilterMetricTagsOutcome::NoChange,
                Some((filtered_ctx, removed_tags)) => {
                    *metric.context_mut() = filtered_ctx.clone();
                    FilterMetricTagsOutcome::Modified {
                        removed_tags: *removed_tags,
                    }
                }
            };
        }

        if self.context_cache_capacity > 0 {
            self.cache_stats.misses += 1;
        }
        let original_context = (self.context_cache_capacity > 0).then(|| metric.context().clone());
        let outcome = filter_metric_tags(metric, &mut self.view_state, &self.filters);

        if let Some(original_context) = original_context {
            match outcome {
                FilterMetricTagsOutcome::RuleMiss => {}
                FilterMetricTagsOutcome::NoChange => {
                    self.insert_cache_entry(original_context, None);
                }
                FilterMetricTagsOutcome::Modified { removed_tags } => {
                    self.insert_cache_entry(original_context, Some((metric.context().clone(), removed_tags)));
                }
            }
        }

        outcome
    }

    fn insert_cache_entry(&mut self, original: Context, filtered: Option<(Context, usize)>) {
        if self.context_cache.len() >= self.context_cache_capacity {
            self.cache_stats.evictions += self.context_cache.len() as u64;
            self.context_cache.clear();
        }
        self.context_cache.insert(original, filtered);
    }
}

#[cfg(test)]
mod tests {
    use saluki_core::data_model::{
        event::metric::context::Context,
        tags::{SharedTagSet, TagSet},
    };

    use super::*;

    #[test]
    fn a_removed_tag_counts_once_however_the_tag_sets_hold_it() {
        let entries = vec![MetricTagFilterEntry {
            metric_name: "req.count".to_string(),
            action: FilterAction::Exclude,
            tags: vec!["cluster".to_string()],
        }];
        let mut kernel = TagFilterKernel::new(&entries, &[]);

        let shared_cluster = || [Tag::from("cluster:a")].into_iter().collect::<SharedTagSet>();
        let cluster = || TagSet::from(shared_cluster());
        // Two sources of origin tags, such as a container and the global entity, can give the same tag.
        let repeated_cluster = || {
            let mut tags = shared_cluster();
            tags.extend_from_shared(&shared_cluster());
            assert_eq!(tags.len(), 2);
            TagSet::from(tags)
        };
        for (tags, origin_tags) in [
            (cluster(), TagSet::default()),
            (TagSet::default(), cluster()),
            (cluster(), cluster()),
            (TagSet::default(), repeated_cluster()),
            (cluster(), repeated_cluster()),
        ] {
            let context = Context::from_static_name("req.count")
                .with_tags(tags)
                .with_origin_tags(origin_tags);
            let mut counter = Metric::counter(context, 1.0);
            assert_eq!(
                kernel.apply(&mut counter),
                FilterMetricTagsOutcome::Modified { removed_tags: 1 }
            );
            assert!(counter.context().tags().is_empty());
            assert!(counter.context().origin_tags().is_empty());
        }
    }

    #[test]
    fn excludes_and_replaces_tags_on_counters_and_sketches_only() {
        let entries = vec![MetricTagFilterEntry {
            metric_name: "req.count".to_string(),
            action: FilterAction::Exclude,
            tags: vec!["drop_me".to_string()],
        }];
        let value_allowlists = vec![MetricTagValueAllowlistEntry {
            metric_prefix: "req.".to_string(),
            tag_name: "status".to_string(),
            values: vec!["200".to_string()],
            on_miss: TagValueMismatchAction::Replace,
            replacement: "other".to_string(),
        }];

        let mut kernel = TagFilterKernel::new(&entries, &value_allowlists);

        let mut counter = Metric::counter(
            Context::from_static_parts("req.count", &["drop_me:1", "status:500", "env:prod"]),
            1.0,
        );
        assert_eq!(
            kernel.apply(&mut counter),
            FilterMetricTagsOutcome::Modified { removed_tags: 2 }
        );
        assert!(!counter.context().tags().has_tag(Tag::from("drop_me:1")));
        assert!(counter.context().tags().has_tag(Tag::from("status:other")));
        assert!(counter.context().tags().has_tag(Tag::from("env:prod")));

        // Repeat with the same original context to exercise the per-context cache hit path.
        let mut counter_hit = Metric::counter(
            Context::from_static_parts("req.count", &["drop_me:1", "status:500", "env:prod"]),
            2.0,
        );
        assert_eq!(
            kernel.apply(&mut counter_hit),
            FilterMetricTagsOutcome::Modified { removed_tags: 2 }
        );
        assert_eq!(counter_hit.context(), counter.context());

        // Gauges are not eligible and remain untouched.
        let mut gauge = Metric::gauge(
            Context::from_static_parts("req.count", &["drop_me:1", "status:500"]),
            1.0,
        );
        assert_eq!(kernel.apply(&mut gauge), FilterMetricTagsOutcome::RuleMiss);
        assert!(gauge.context().tags().has_tag(Tag::from("drop_me:1")));
    }
}
