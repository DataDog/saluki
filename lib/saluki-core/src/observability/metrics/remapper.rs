//! Remapper rules for translating source metrics into a different name and tag shape.
//!
//! A [`RemapperRule`] declares how to match a source metric (by name, optionally with a required
//! tag set, required tag keys, and rejected tags) and how the matched metric should be rewritten: a new name, a set
//! of tags copied and/or renamed from the source, and an optional set of additional fixed tags.
//! Rules also carry optional help text that the renderer emits in the Prometheus `# HELP` header.

use stringtheory::MetaString;

use crate::data_model::event::metric::context::{Context, ContextTags};
use crate::data_model::tags::BorrowedTag;

/// A metric remapping rule.
///
/// Rules define the basic matching behavior (metric name, and optionally tags) as well as how to
/// remap the new copy of the metric. This can include copying tags as-is from the source metric,
/// copying specific tags over with a new name, and adding an additional fixed set of tags to the
/// new metric.
#[derive(Clone)]
pub struct RemapperRule {
    existing_name: &'static str,
    existing_tags: &'static [&'static str],
    required_tag_keys: Vec<&'static str>,
    rejected_tags: Vec<&'static str>,
    new_name: &'static str,
    remapped_tags: Vec<(&'static str, &'static str)>,
    additional_tags: Vec<MetaString>,
    all_original_tags_except: Option<Vec<&'static str>>,
    continue_matching: bool,
    sum_gauges: bool,
    help_text: Option<&'static str>,
}

impl RemapperRule {
    /// Creates a new `RemapperRule` that matches a source metric by name only.
    pub fn by_name(existing_name: &'static str, new_name: &'static str) -> Self {
        Self {
            existing_name,
            existing_tags: &[],
            required_tag_keys: Vec::new(),
            rejected_tags: Vec::new(),
            new_name,
            remapped_tags: Vec::new(),
            additional_tags: Vec::new(),
            all_original_tags_except: None,
            continue_matching: false,
            sum_gauges: false,
            help_text: None,
        }
    }

    /// Creates a new `RemapperRule` that matches a source metric by name and tags.
    pub fn by_name_and_tags(
        existing_name: &'static str, existing_tags: &'static [&'static str], new_name: &'static str,
    ) -> Self {
        Self {
            existing_name,
            existing_tags,
            required_tag_keys: Vec::new(),
            rejected_tags: Vec::new(),
            new_name,
            remapped_tags: Vec::new(),
            additional_tags: Vec::new(),
            all_original_tags_except: None,
            continue_matching: false,
            sum_gauges: false,
            help_text: None,
        }
    }

    /// Adds a set of tag names that must be present on the source metric, with any value, for this rule to match.
    ///
    /// This is useful when the same metric name is emitted both with and without a given tag (for example, an
    /// aggregate series alongside per-dimension series), and only the tagged series should be remapped.
    ///
    /// This method is additive, so it can be called multiple times to add more required tag keys.
    pub fn with_required_tag_keys<I>(mut self, required_tag_keys: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.required_tag_keys.extend(required_tag_keys);
        self
    }

    /// Adds a set of tags that make this rule reject a source metric that carries any of them.
    ///
    /// Tags are matched exactly, in the same `key:value` (or bare) form as the tags given to
    /// [`by_name_and_tags`][Self::by_name_and_tags]. This is useful when a metric is emitted by components for
    /// different purposes and only some of them should be remapped.
    ///
    /// Unlike [`with_all_original_tags_except`][Self::with_all_original_tags_except], which controls which tags are
    /// copied onto the remapped metric, this decides whether the metric is remapped at all.
    ///
    /// A metric this rule rejects is still offered to the rules that follow it, so excluding a metric from a set of
    /// rules requires rejecting it on every rule that could match it.
    ///
    /// This method is additive, so it can be called multiple times to add more rejected tags.
    pub fn rejecting_tags<I>(mut self, rejected_tags: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.rejected_tags.extend(rejected_tags);
        self
    }

    /// Adds a set of tags to remap from the source metric by changing their name.
    ///
    /// Remapped tags must be given in the form of `(source_tag, destination_tag)`. If a tag by the name `source_tag` is
    /// found in the source metric, it's copied to the remapped metric with a name of `destination_tag`.
    ///
    /// This method is additive, so it can be called multiple times to add more remapped tags. Tag remapping is
    /// order-dependent, so if a tag is configured to be remapped, or copied, multiple times, then the first match will
    /// take precedence.
    pub fn with_remapped_tags<I>(mut self, remapped_tags: I) -> Self
    where
        I: IntoIterator<Item = (&'static str, &'static str)>,
    {
        self.remapped_tags.extend(remapped_tags);
        self
    }

    /// Adds a set of tags to remap from the source metric without changing their name.
    ///
    /// Remapped tags must be given in the form of `source_tag`. If a tag by the name `source_tag` is found in the
    /// source metric, it's copied to the remapped metric with the same name.
    ///
    /// This method is additive, so it can be called multiple times to add more original tags. Tag remapping is
    /// order-dependent, so if a tag is configured to be copied, or remapped, multiple times, then the first match will
    /// take precedence.
    pub fn with_original_tags<I>(mut self, original_tags: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.remapped_tags
            .extend(original_tags.into_iter().map(|tag| (tag, tag)));
        self
    }

    /// Adds a fixed set of tags to add to the remapped metric.
    ///
    /// Additional tags are given in the form of `tag`, which can be any valid tag value: bare or key/value.
    ///
    /// This method is additive, so it can be called multiple times to add more additional tags.
    pub fn with_additional_tags<I>(mut self, additional_tags: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.additional_tags
            .extend(additional_tags.into_iter().map(MetaString::from_static));
        self
    }

    /// Copies all source tags except tags whose names are in `excluded_tags`.
    ///
    /// This is useful when a metric carries a dynamic set of labels alongside component-specific tags.
    /// Explicit copies and renames configured with `with_original_tags` or `with_remapped_tags` take precedence:
    /// their source names are not copied again, even if also listed in `excluded_tags`. Exclusions apply only
    /// to this catch-all copy, not to explicit mappings. Output order is explicit mappings in rule order,
    /// remaining source tags in source order, then `with_additional_tags`.
    ///
    /// To keep output tag names unique, source tags that share a name with a renamed or additional tag are not
    /// copied, and only the first value of a repeated source tag name is copied.
    ///
    /// Calling this method again replaces the previous exclusion list.
    pub fn with_all_original_tags_except<I>(mut self, excluded_tags: I) -> Self
    where
        I: IntoIterator<Item = &'static str>,
    {
        self.all_original_tags_except = Some(excluded_tags.into_iter().collect());
        self
    }

    /// Allows later rules to also match the same source metric.
    pub fn with_continued_matching(mut self) -> Self {
        self.continue_matching = true;
        self
    }

    /// Sums gauges that remap to the same name and tags, instead of keeping the latest one.
    ///
    /// Remapping can drop the tags that told two source series apart, such as a component ID, so that they share one
    /// remapped identity. For a gauge that's a total across them, such as a queue size, this reports their sum rather
    /// than whichever one was seen last.
    pub fn with_summed_gauges(mut self) -> Self {
        self.sum_gauges = true;
        self
    }

    /// Sets the Prometheus `# HELP` text that should be emitted alongside the remapped metric.
    ///
    /// Some downstream collectors (notably the Datadog Agent's OpenMetrics check) require a
    /// specific help text on overlapped metric names. Setting this here keeps the help text next
    /// to the rule that produces the name.
    pub fn with_help_text(mut self, help_text: &'static str) -> Self {
        self.help_text = Some(help_text);
        self
    }

    /// Returns `true` if matching should continue after this rule matches.
    pub const fn should_continue_matching(&self) -> bool {
        self.continue_matching
    }

    /// Returns `true` if gauges that remap to the same name and tags are summed.
    pub const fn sums_gauges(&self) -> bool {
        self.sum_gauges
    }

    /// Returns the remapped metric name produced by this rule.
    pub const fn remapped_name(&self) -> &'static str {
        self.new_name
    }

    /// Returns the help text associated with this rule, if any.
    pub const fn help_text(&self) -> Option<&'static str> {
        self.help_text
    }

    /// Attempts to match the given context against this rule.
    ///
    /// If the rule matches, returns a [`RemappedMetric`] containing the new metric name and tags.
    pub fn try_match_no_context(&self, context: &Context) -> Option<RemappedMetric> {
        if context.name() != self.existing_name {
            return None;
        }

        let metric_tags = context.tags();
        for existing_tag in self.existing_tags {
            if !metric_tags.has_tag(existing_tag) {
                return None;
            }
        }

        if self
            .rejected_tags
            .iter()
            .any(|rejected_tag| metric_tags.has_tag(rejected_tag))
        {
            return None;
        }

        if self
            .required_tag_keys
            .iter()
            .any(|required_tag_key| metric_tags.get_single_tag(required_tag_key).is_none())
        {
            return None;
        }

        let tags = self.build_remapped_tags(metric_tags);
        Some(RemappedMetric {
            name: self.new_name,
            tags,
        })
    }

    /// Builds the remapped tags for a matched metric.
    fn build_remapped_tags(&self, metric_tags: ContextTags<'_>) -> Vec<MetaString> {
        let mut new_tags = vec![];

        for (original_tag_name, new_tag_name) in &self.remapped_tags {
            if let Some(tag) = metric_tags.get_single_tag(original_tag_name) {
                if original_tag_name == new_tag_name {
                    // Copy the whole tag since the name isn't changing.
                    new_tags.push(MetaString::from(tag));
                } else {
                    // Build our new tag if this one has a value.
                    match BorrowedTag::from(tag).value() {
                        Some(value) => {
                            new_tags.push(MetaString::from(format!("{}:{}", new_tag_name, value)));
                        }
                        None => {
                            new_tags.push(MetaString::from(*new_tag_name));
                        }
                    }
                }
            }
        }

        if let Some(excluded_tags) = &self.all_original_tags_except {
            let mut copied_names = Vec::new();
            for tag in metric_tags {
                let name = BorrowedTag::from(tag).name();
                if excluded_tags.contains(&name)
                    || copied_names.contains(&name)
                    || self
                        .remapped_tags
                        .iter()
                        .any(|(source, destination)| *source == name || *destination == name)
                    || self
                        .additional_tags
                        .iter()
                        .any(|additional| additional.split_once(':').map_or(&**additional, |(n, _)| n) == name)
                {
                    continue;
                }
                copied_names.push(name);
                new_tags.push(MetaString::from(tag));
            }
        }

        for additional_tag in &self.additional_tags {
            new_tags.push(additional_tag.clone());
        }

        new_tags
    }
}

/// A metric that has been remapped by a [`RemapperRule`].
pub struct RemappedMetric {
    /// The remapped metric name.
    pub name: &'static str,

    /// The remapped tags in `key:value` (or bare) format.
    pub tags: Vec<MetaString>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_model::event::metric::context::Context;

    struct MatchCase {
        description: &'static str,
        rule: RemapperRule,
        context: Context,
        expected_name: Option<&'static str>,
    }

    #[test]
    fn matches_by_name_and_required_tags() {
        let cases = [
            MatchCase {
                description: "by_name matches on the metric name alone",
                rule: RemapperRule::by_name("src.metric", "dst.metric"),
                context: Context::from_static_parts("src.metric", &["env:prod"]),
                expected_name: Some("dst.metric"),
            },
            MatchCase {
                description: "by_name rejects a different metric name",
                rule: RemapperRule::by_name("src.metric", "dst.metric"),
                context: Context::from_static_parts("other.metric", &["env:prod"]),
                expected_name: None,
            },
            MatchCase {
                description: "by_name_and_tags matches when every required tag is present",
                rule: RemapperRule::by_name_and_tags("src.metric", &["env:prod", "role:api"], "dst.metric"),
                context: Context::from_static_parts("src.metric", &["env:prod", "role:api", "extra:1"]),
                expected_name: Some("dst.metric"),
            },
            MatchCase {
                description: "by_name_and_tags rejects when a required tag has a different value",
                rule: RemapperRule::by_name_and_tags("src.metric", &["env:prod"], "dst.metric"),
                context: Context::from_static_parts("src.metric", &["env:dev"]),
                expected_name: None,
            },
            MatchCase {
                description: "by_name_and_tags rejects when only one of several required tags is present",
                rule: RemapperRule::by_name_and_tags("src.metric", &["env:prod", "role:api"], "dst.metric"),
                context: Context::from_static_parts("src.metric", &["env:prod"]),
                expected_name: None,
            },
            MatchCase {
                description: "with_required_tag_keys matches when the tag key is present with any value",
                rule: RemapperRule::by_name("src.metric", "dst.metric").with_required_tag_keys(["domain"]),
                context: Context::from_static_parts("src.metric", &["domain:example.com"]),
                expected_name: Some("dst.metric"),
            },
            MatchCase {
                description: "with_required_tag_keys rejects when the tag key is absent",
                rule: RemapperRule::by_name("src.metric", "dst.metric").with_required_tag_keys(["domain"]),
                context: Context::from_static_parts("src.metric", &["component_id:forwarder"]),
                expected_name: None,
            },
            MatchCase {
                description: "rejecting_tags rejects a metric that carries a rejected tag",
                rule: RemapperRule::by_name("src.metric", "dst.metric").rejecting_tags(["purpose:validation"]),
                context: Context::from_static_parts("src.metric", &["domain:example.com", "purpose:validation"]),
                expected_name: None,
            },
            MatchCase {
                description: "rejecting_tags matches when the rejected tag is absent",
                rule: RemapperRule::by_name("src.metric", "dst.metric").rejecting_tags(["purpose:validation"]),
                context: Context::from_static_parts("src.metric", &["domain:example.com"]),
                expected_name: Some("dst.metric"),
            },
            MatchCase {
                description: "rejecting_tags only rejects the exact rejected tag value",
                rule: RemapperRule::by_name("src.metric", "dst.metric").rejecting_tags(["purpose:validation"]),
                context: Context::from_static_parts("src.metric", &["purpose:other"]),
                expected_name: Some("dst.metric"),
            },
            MatchCase {
                description: "rejecting_tags rejects when any of several rejected tags is present",
                rule: RemapperRule::by_name("src.metric", "dst.metric")
                    .rejecting_tags(["purpose:validation"])
                    .rejecting_tags(["purpose:probe"]),
                context: Context::from_static_parts("src.metric", &["purpose:probe"]),
                expected_name: None,
            },
        ];

        for case in cases {
            let actual = case
                .rule
                .try_match_no_context(&case.context)
                .map(|remapped| remapped.name);
            assert_eq!(actual, case.expected_name, "case: {}", case.description);
        }
    }

    fn remapped_tags(rule: &RemapperRule, context: &Context) -> Vec<String> {
        rule.try_match_no_context(context)
            .expect("rule should match")
            .tags
            .iter()
            .map(|tag| tag.as_ref().to_string())
            .collect()
    }

    #[test]
    fn copies_original_tags_and_renames_remapped_tags() {
        // `with_original_tags` copies a tag unchanged; `with_remapped_tags` copies its value under a new
        // key. Output order follows the rule's configured order, not the source metric's tag order.
        let rule = RemapperRule::by_name("src.metric", "dst.metric")
            .with_original_tags(["region"])
            .with_remapped_tags([("host", "hostname")]);
        let context = Context::from_static_parts("src.metric", &["region:us-east-1", "host:web01"]);

        assert_eq!(remapped_tags(&rule, &context), ["region:us-east-1", "hostname:web01"]);
    }

    #[test]
    fn copies_dynamic_original_tags_excluding_component_tags() {
        let rule = RemapperRule::by_name_and_tags("src.metric", &["component_id:dsd_agg"], "dst.metric")
            .with_all_original_tags_except(["component_id"]);
        let context = Context::from_static_parts(
            "src.metric",
            &["component_id:dsd_agg", "pod_name:pod-1", "kube_namespace:default"],
        );

        let tags = remapped_tags(&rule, &context);
        assert_eq!(tags.len(), 2);
        assert!(tags.contains(&"pod_name:pod-1".to_string()));
        assert!(tags.contains(&"kube_namespace:default".to_string()));
    }

    #[test]
    fn copied_dynamic_tags_never_duplicate_output_tag_names() {
        let rule = RemapperRule::by_name("src.metric", "dst.metric")
            .with_remapped_tags([("source", "renamed")])
            .with_additional_tags(["fixed:value"])
            .with_all_original_tags_except(["component_id"]);
        let context = Context::from_static_parts(
            "src.metric",
            &["source:a", "renamed:b", "fixed:c", "multi:x", "multi:y", "kept:z"],
        );

        let tags = remapped_tags(&rule, &context);
        let mut names: Vec<_> = tags.iter().map(|tag| tag.split_once(':').unwrap().0).collect();
        names.sort_unstable();
        assert_eq!(names, ["fixed", "kept", "multi", "renamed"]);
        assert!(tags.contains(&"renamed:a".to_string()));
        assert!(tags.contains(&"fixed:value".to_string()));
    }

    #[test]
    fn appends_additional_fixed_tags_after_copied_tags() {
        let rule = RemapperRule::by_name("src.metric", "dst.metric")
            .with_original_tags(["region"])
            .with_additional_tags(["source:internal"]);
        let context = Context::from_static_parts("src.metric", &["region:us-east-1"]);

        assert_eq!(remapped_tags(&rule, &context), ["region:us-east-1", "source:internal"]);
    }

    #[test]
    fn skips_remapped_tags_absent_from_the_source_metric() {
        // The `host` tag isn't present on the source metric, so it contributes no remapped tag.
        let rule = RemapperRule::by_name("src.metric", "dst.metric").with_remapped_tags([("host", "hostname")]);
        let context = Context::from_static_parts("src.metric", &["region:us-east-1"]);

        assert!(remapped_tags(&rule, &context).is_empty());
    }

    #[test]
    fn exposes_continue_matching_and_help_text_accessors() {
        let rule = RemapperRule::by_name("src.metric", "dst.metric");
        assert_eq!(rule.remapped_name(), "dst.metric");
        assert!(!rule.should_continue_matching());
        assert_eq!(rule.help_text(), None);

        let rule = rule.with_continued_matching().with_help_text("some help text");
        assert!(rule.should_continue_matching());
        assert_eq!(rule.help_text(), Some("some help text"));
    }
}
