//! OTLP metric dimensions.

use otlp_protos::opentelemetry::proto::common::v1 as otlp_common;
use saluki_core::data_model::tags::{SharedTagSet, Tag, TagSet};
use stringtheory::MetaString;

use super::internal::utils::format_key_value_tag;
use crate::common::otlp::value::otlp_value_as_string;

/// A helper struct for building the identity of a metric.
#[derive(Clone, Debug, Default)]
pub struct Dimensions {
    pub name: String,
    pub tags: SharedTagSet,
    pub host: Option<MetaString>,
    pub origin_id: Option<String>,

    /// The product detail of the metric origin, from the instrumentation scope.
    ///
    /// It is not part of the identity of the metric: two scopes that send the same series share its cumulative state.
    pub origin_product_detail: u32,
}

impl Dimensions {
    /// Creates a new `Dimensions` with a suffix added to the name.
    pub fn with_suffix(&self, suffix: &str) -> Self {
        Self {
            name: format!("{}.{}", self.name, suffix),
            tags: self.tags.clone(),
            host: self.host.clone(),
            origin_id: self.origin_id.clone(),
            origin_product_detail: self.origin_product_detail,
        }
    }

    /// Creates a new `Dimensions` with additional tags, structurally sharing the existing tags.
    pub fn add_tags<I>(&self, tags_to_add: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        let additions: SharedTagSet = tags_to_add
            .into_iter()
            .filter(|tag| !self.tags.has_tag(tag))
            .map(Tag::from)
            .collect();

        let mut tags = self.tags.clone();
        tags.extend_from_shared(&additions);

        Self {
            name: self.name.clone(),
            tags,
            host: self.host.clone(),
            origin_id: self.origin_id.clone(),
            origin_product_detail: self.origin_product_detail,
        }
    }

    /// Creates a new `Dimensions` with tags from an OTLP attribute map.
    ///
    /// Every attribute value becomes a tag, as [`otlp_value_as_string`] renders it.
    ///
    /// When `shadowing_resource_attributes` is `Some`, any data-point attribute whose key also
    /// appears in the resource attributes is skipped. This matches the Agent, where resource
    /// attributes overwrite colliding data-point attributes when they are added as tags.
    pub fn with_attribute_map(
        &self, attributes: &[otlp_common::KeyValue], shadowing_resource_attributes: Option<&[otlp_common::KeyValue]>,
    ) -> Self {
        if attributes.is_empty() {
            return self.clone();
        }

        let mut tag_set = TagSet::default();
        for kv in attributes {
            if let Some(resource_attributes) = shadowing_resource_attributes {
                if resource_attributes.iter().any(|resource_kv| resource_kv.key == kv.key) {
                    continue;
                }
            }

            let value = kv.value.as_ref().and_then(|v| v.value.as_ref());
            // Every value type becomes a tag, written as the Agent's `pcommon.Value.AsString` writes it. Empty values,
            // including unset ones, render as `n/a`, matching the Agent's `FormatKeyValueTag`.
            tag_set.insert_tag(format_key_value_tag(&kv.key, &otlp_value_as_string(value)));
        }

        let mut tags = tag_set.into_shared();
        tags.extend_from_shared(&self.tags);

        Self {
            name: self.name.clone(),
            tags,
            host: self.host.clone(),
            origin_id: self.origin_id.clone(),
            origin_product_detail: self.origin_product_detail,
        }
    }

    /// Creates a canonical cache key for the dimension set.
    #[cfg(test)]
    pub fn get_cache_key(&self) -> String {
        let mut dimensions: Vec<String> = self.tags.into_iter().map(|t| t.to_string()).collect();

        dimensions.push(format!("name:{}", self.name));

        if let Some(host) = &self.host {
            dimensions.push(format!("host:{}", host));
        }
        if let Some(origin_id) = &self.origin_id {
            dimensions.push(format!("originID:{}", origin_id));
        }

        // Sort the dimensions alphabetically to ensure a canonical key.
        dimensions.sort();

        // Join with a null character separator.
        dimensions.join("\0")
    }
}

#[cfg(test)]
mod tests {
    use otlp_common::{any_value::Value, AnyValue, KeyValue};
    use saluki_common::collections::FastHashSet;
    use saluki_core::data_model::tags::{Tag, TagSet};

    use super::*;

    fn attr(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    fn dims_with_tags(name: &str, tags: &[&str]) -> Dimensions {
        let tag_set: TagSet = tags.iter().map(|t| Tag::from(*t)).collect();
        Dimensions {
            name: name.to_string(),
            tags: tag_set.into_shared(),
            host: None,
            origin_id: None,
            origin_product_detail: 0,
        }
    }

    #[test]
    fn derived_dimensions_preserve_the_origin() {
        let dimensions = Dimensions {
            name: "http.request.duration".to_string(),
            tags: TagSet::default().into_shared(),
            host: None,
            origin_id: Some("container_id://container-123".to_string()),
            origin_product_detail: 224,
        };

        for derived in [
            dimensions.with_suffix("count"),
            dimensions.add_tags(["env:prod".to_string()]),
            dimensions.with_attribute_map(&[attr("env", Value::StringValue("prod".to_string()))], None),
            dimensions.with_attribute_map(&[], None),
        ] {
            assert_eq!(derived.origin_id.as_deref(), Some("container_id://container-123"));
            assert_eq!(derived.origin_product_detail, 224);
        }
    }

    #[test]
    fn add_tags_preserves_order_deduplication_and_base() {
        let base = dims_with_tags("http.request.duration", &["env:prod", "service:web", "lower_bound:1.0"]);
        let extended = base.add_tags(["lower_bound:1.0".to_string(), "upper_bound:2.0".to_string()]);

        let extended_tags: Vec<&str> = extended.tags.into_iter().map(|t| t.as_str()).collect();
        assert_eq!(
            extended_tags,
            vec!["env:prod", "service:web", "lower_bound:1.0", "upper_bound:2.0"]
        );

        let base_tags: Vec<&str> = base.tags.into_iter().map(|t| t.as_str()).collect();
        assert_eq!(base_tags, vec!["env:prod", "service:web", "lower_bound:1.0"]);
    }

    #[test]
    fn cache_key_is_independent_of_tag_order() {
        let first = dims_with_tags("http.request.duration", &["service:web", "env:prod"]);
        let second = dims_with_tags("http.request.duration", &["env:prod", "service:web"]);

        assert_eq!(first.get_cache_key(), second.get_cache_key());
    }

    #[test]
    fn add_tags_preserves_canonical_cache_key() {
        let base = dims_with_tags("http.request.duration", &["service:web", "env:prod"]);
        let extended = base.add_tags(["lower_bound:1.0".to_string(), "upper_bound:2.0".to_string()]);

        let expected = [
            "env:prod",
            "lower_bound:1.0",
            "name:http.request.duration",
            "service:web",
            "upper_bound:2.0",
        ]
        .join("\0");
        assert_eq!(extended.get_cache_key(), expected);
    }

    #[test]
    fn with_attribute_map_writes_every_value_as_the_agent_does() {
        let attributes = vec![
            attr("blob", Value::BytesValue(vec![1, 2, 3])),
            attr("small", Value::DoubleValue(1e-7)),
            KeyValue {
                key: "none".to_string(),
                value: None,
            },
        ];

        let dimensions = Dimensions::default().with_attribute_map(&attributes, None);

        let tags: FastHashSet<&str> = dimensions.tags.into_iter().map(|tag| tag.as_str()).collect();
        assert_eq!(tags, FastHashSet::from_iter(["blob:AQID", "small:1e-7", "none:n/a"]));
    }

    #[test]
    fn with_attribute_map_skips_an_attribute_shadowed_by_an_unset_resource_attribute() {
        let attributes = [attr("k", Value::IntValue(1)), attr("other", Value::BoolValue(true))];
        let resource_attributes = [KeyValue {
            key: "k".to_string(),
            value: None,
        }];

        let dimensions = Dimensions::default().with_attribute_map(&attributes, Some(&resource_attributes));

        let tags: Vec<&str> = dimensions.tags.into_iter().map(|tag| tag.as_str()).collect();
        assert_eq!(tags, vec!["other:true"]);
    }
}
