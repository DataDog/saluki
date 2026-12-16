use otlp_protos::opentelemetry::proto::common::v1 as otlp_common;
use saluki_core::data_model::tags::SharedTagSet;

use super::{origin_id_from_attributes, tags_from_attributes_with_repeats, ResourceAttributeTagMode};

pub struct AttributeTranslator {}

impl AttributeTranslator {
    pub fn new() -> Self {
        Self {}
    }

    /// Returns mapped tags, optionally including every scalar attribute under its original key.
    ///
    /// A tag that several attributes map to occurs once per attribute, as in the Agent.
    pub fn tags_from_attributes(
        &self, attributes: &[otlp_common::KeyValue], mode: ResourceAttributeTagMode,
    ) -> SharedTagSet {
        tags_from_attributes_with_repeats(attributes, mode)
    }

    pub fn origin_id_from_attributes(&self, attributes: &[otlp_common::KeyValue]) -> Option<String> {
        origin_id_from_attributes(attributes)
    }
}
