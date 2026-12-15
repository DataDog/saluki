//! OTLP semantic conventions for attributes.

use std::sync::LazyLock;

use opentelemetry_semantic_conventions::{resource::*, trace::*};
use otlp_protos::opentelemetry::proto::common::v1::{self as otlp_common, any_value::Value};
use saluki_common::collections::{FastHashMap, FastHashSet};
use saluki_core::data_model::tags::{SharedTagSet, TagSet};

use crate::common::otlp::source::extract_serverless_tags_from_resource_attributes;
use crate::common::otlp::util::extract_container_tags_from_resource_attributes;
use crate::common::otlp::value::otlp_value_as_string;

pub mod translator;

/// Controls which resource attributes are converted into tags.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResourceAttributeTagMode {
    /// Add only recognized mappings (semantic-convention, Kubernetes, Datadog, and container).
    Mapped,
    /// Add recognized mappings plus every attribute under its original key, its value written as the Agent's
    /// `pcommon.Value.AsString` writes it.
    All,
}

static CORE_MAPPING: LazyLock<FastHashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut m = FastHashMap::default();
    m.insert("deployment.environment", "env"); // For older semconv versions
    m.insert(DEPLOYMENT_ENVIRONMENT_NAME, "env");
    m.insert(SERVICE_NAME, "service");
    m.insert(SERVICE_VERSION, "version");
    m.insert(SERVICE_NAMESPACE, "service.namespace");
    m.insert(SERVICE_INSTANCE_ID, "service.instance.id");
    m
});

// Kubernetes mappings defines the mapping between Kubernetes conventions (both general and Datadog specific)
// and Datadog Agent conventions. The Datadog Agent conventions can be found at
// https://github.com/DataDog/datadog-agent/blob/e081bed/pkg/tagger/collectors/const.go and
// https://github.com/DataDog/datadog-agent/blob/e081bed/pkg/util/kubernetes/const.go
static KUBERNETES_MAPPING: LazyLock<FastHashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut m = FastHashMap::default();
    // Standard Datadog labels
    m.insert("tags.datadoghq.com/env", "env");
    m.insert("tags.datadoghq.com/service", "service");
    m.insert("tags.datadoghq.com/version", "version");

    // Standard Kubernetes labels
    m.insert("app.kubernetes.io/name", "kube_app_name");
    m.insert("app.kubernetes.io/instance", "kube_app_instance");
    m.insert("app.kubernetes.io/version", "kube_app_version");
    m.insert("app.kubernetes.io/component", "kube_app_component");
    m.insert("app.kubernetes.io/part-of", "kube_app_part_of");
    m.insert("app.kubernetes.io/managed-by", "kube_app_managed_by");
    m
});

// Kubernetes out of the box Datadog tags
// https://docs.datadoghq.com/containers/kubernetes/tag/?tab=containerizedagent#out-of-the-box-tags
// https://github.com/DataDog/datadog-agent/blob/d33d042d6786e8b85f72bb627fbf06ad8a658031/comp/core/tagger/taggerimpl/collectors/workloadmeta_extract.go
// A resource attribute with one of these keys becomes a tag of the same name. The translator doesn't check the
// value: an empty, non-string, or missing value gives a tag with an empty value, such as `env:`. The Agent does the
// same.
// Note: if any OTel semantics happen to overlap with these tag names, they will also be added as Datadog tags.
static KUBERNETES_DD_TAGS: LazyLock<FastHashSet<&'static str>> = LazyLock::new(|| {
    let tags = vec![
        "architecture",
        "availability-zone",
        "chronos_job",
        "chronos_job_owner",
        "cluster_name",
        "container_id",
        "container_name",
        "dd_remote_config_id",
        "dd_remote_config_rev",
        "display_container_name",
        "docker_image",
        "ecs_cluster_name",
        "ecs_container_name",
        "eks_fargate_node",
        "env",
        "git.commit.sha",
        "git.repository_url",
        "image_id",
        "image_name",
        "image_tag",
        "kube_app_component",
        "kube_app_instance",
        "kube_app_managed_by",
        "kube_app_name",
        "kube_app_part_of",
        "kube_app_version",
        "kube_container_name",
        "kube_cronjob",
        "kube_daemon_set",
        "kube_deployment",
        "kube_job",
        "kube_namespace",
        "kube_ownerref_kind",
        "kube_ownerref_name",
        "kube_priority_class",
        "kube_qos",
        "kube_replica_set",
        "kube_replication_controller",
        "kube_service",
        "kube_stateful_set",
        "language",
        "marathon_app",
        "mesos_task",
        "nomad_dc",
        "nomad_group",
        "nomad_job",
        "nomad_namespace",
        "nomad_task",
        "oshift_deployment",
        "oshift_deployment_config",
        "os_name",
        "os_version",
        "persistentvolumeclaim",
        "pod_name",
        "pod_phase",
        "rancher_container",
        "rancher_service",
        "rancher_stack",
        "region",
        "service",
        "short_image",
        "swarm_namespace",
        "swarm_service",
        "task_name",
        "task_family",
        "task_version",
        "task_arn",
        "version",
    ];
    tags.into_iter().collect()
});

// HTTPMappings defines the mapping between OpenTelemetry semantic conventions
// and Datadog Agent conventions for HTTP attributes.
pub static HTTP_MAPPINGS: LazyLock<FastHashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut m = FastHashMap::default();
    m.insert(CLIENT_ADDRESS, "http.client_ip");
    m.insert(HTTP_RESPONSE_BODY_SIZE, "http.response.content_length");
    m.insert(HTTP_RESPONSE_STATUS_CODE, "http.status_code");
    m.insert(HTTP_REQUEST_BODY_SIZE, "http.request.content_length");
    m.insert("http.request.header.referrer", "http.referrer"); // No semconv for this one
    m.insert(HTTP_REQUEST_METHOD, "http.method");
    m.insert(HTTP_ROUTE, "http.route");
    m.insert(NETWORK_PROTOCOL_VERSION, "http.version");
    m.insert(SERVER_ADDRESS, "http.server_name");
    m.insert(URL_FULL, "http.url");
    m.insert(USER_AGENT_ORIGINAL, "http.useragent");
    m
});

/// Returns `true` if `key` is one of the Datadog tag keys that the translator takes from resource attributes
/// (`KubernetesDDTags`).
pub fn is_kubernetes_dd_tag(key: &str) -> bool {
    KUBERNETES_DD_TAGS.contains(key)
}

/// Returns the tags of the resource attributes, each tag once.
pub fn tags_from_attributes(attributes: &[otlp_common::KeyValue], mode: ResourceAttributeTagMode) -> TagSet {
    repeated_tags_from_attributes(attributes, mode)
        .layers
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// Returns the tags of the resource attributes, with each repeat of a tag kept.
///
/// The Agent's `TagsFromAttributes` returns a list, so a tag that two attributes map to, such as `kube_namespace`
/// from both `k8s.namespace.name` and `kube_namespace`, occurs twice. The cumulative metrics cache key counts each
/// occurrence, so two series that differ only in such a repeat keep separate baselines, as in the Agent.
pub fn tags_from_attributes_with_repeats(
    attributes: &[otlp_common::KeyValue], mode: ResourceAttributeTagMode,
) -> SharedTagSet {
    repeated_tags_from_attributes(attributes, mode).into_shared()
}

fn repeated_tags_from_attributes(attributes: &[otlp_common::KeyValue], mode: ResourceAttributeTagMode) -> RepeatedTags {
    let mut tags = RepeatedTags::default();

    if let Some(tag) = process_identifier_tag(attributes) {
        tags.insert_tag(tag);
    }

    for kv in attributes {
        let value = kv.value.as_ref().and_then(|v| v.value.as_ref());

        // Kubernetes DD tags
        if KUBERNETES_DD_TAGS.contains(kv.key.as_str()) {
            let s_val = match value {
                Some(Value::StringValue(s_val)) => s_val.as_str(),
                _ => "",
            };
            tags.insert_tag(format!("{}:{}", kv.key, s_val));
        }

        match (kv.key.as_str(), value) {
            // System attributes
            (OS_TYPE, Some(Value::StringValue(s_val))) if !s_val.is_empty() => {
                tags.insert_tag(format!("{}:{}", OS_TYPE, s_val));
            }

            // Other mappings
            (key, Some(Value::StringValue(s_val))) if !s_val.is_empty() => {
                // core attributes mapping
                if let Some(datadog_key) = CORE_MAPPING.get(key) {
                    tags.insert_tag(format!("{}:{}", datadog_key, s_val));
                }

                // Kubernetes labels mapping
                if let Some(datadog_key) = KUBERNETES_MAPPING.get(key) {
                    tags.insert_tag(format!("{}:{}", datadog_key, s_val));
                }
            }
            _ => {}
        }

        if mode == ResourceAttributeTagMode::All {
            let value = otlp_value_as_string(value);
            // Empty values, including unset ones, render as `n/a`, matching the Agent's `FormatKeyValueTag`.
            let value = if value.is_empty() { "n/a" } else { value.as_ref() };
            tags.insert_tag(format!("{}:{}", kv.key, value));
        }
    }

    // Container Tag mappings
    let mut derived_tags = TagSet::default();
    extract_container_tags_from_resource_attributes(attributes, &mut derived_tags);
    extract_serverless_tags_from_resource_attributes(attributes, &mut derived_tags);
    for tag in derived_tags {
        tags.insert_tag(tag.as_str());
    }

    tags
}

/// A multiset of tags.
///
/// Each layer holds a tag at most once: the first layer holds the first occurrence of each tag, so every distinct tag,
/// the second layer the second occurrence, and so on. Chaining the layers keeps every occurrence when iterating.
#[derive(Default)]
struct RepeatedTags {
    layers: Vec<TagSet>,
}

impl RepeatedTags {
    fn insert_tag<T: AsRef<str>>(&mut self, tag: T) {
        let tag = tag.as_ref();
        match self.layers.iter_mut().find(|layer| !layer.has_tag(tag)) {
            Some(layer) => layer.insert_tag(tag.to_string()),
            None => {
                let mut layer = TagSet::default();
                layer.insert_tag(tag.to_string());
                self.layers.push(layer);
            }
        }
    }

    fn into_shared(self) -> SharedTagSet {
        let mut tags = SharedTagSet::default();
        for layer in self.layers {
            tags.extend_from_shared(&layer.into_shared());
        }
        tags
    }
}

/// Returns the highest-priority non-empty process identifier tag.
///
/// Process IDs and owners participate in origin detection but are not metric tags. When configured to add every
/// resource attribute, [`ResourceAttributeTagMode::All`] still adds their raw attributes by design.
fn process_identifier_tag(attributes: &[otlp_common::KeyValue]) -> Option<String> {
    [
        PROCESS_EXECUTABLE_NAME,
        PROCESS_EXECUTABLE_PATH,
        PROCESS_COMMAND,
        PROCESS_COMMAND_LINE,
    ]
    .into_iter()
    .find_map(|key| {
        attributes.iter().find_map(|attribute| {
            if attribute.key != key {
                return None;
            }

            match attribute.value.as_ref().and_then(|value| value.value.as_ref()) {
                Some(Value::StringValue(value)) if !value.is_empty() => Some(format!("{key}:{value}")),
                _ => None,
            }
        })
    })
}

pub(super) fn origin_id_from_attributes(attributes: &[otlp_common::KeyValue]) -> Option<String> {
    let mut pod_uid = None;

    for kv in attributes {
        if let Some(Value::StringValue(s_val)) = kv.value.as_ref().and_then(|v| v.value.as_ref()) {
            match kv.key.as_str() {
                CONTAINER_ID => {
                    // Container ID is preferred.
                    return Some(format!("container_id://{}", s_val));
                }
                K8S_POD_UID => {
                    pod_uid = Some(s_val.as_str());
                }
                _ => {}
            }
        }
    }

    // Fallback to Kubernetes pod UID.
    pod_uid.map(|uid| format!("kubernetes_pod_uid://{}", uid))
}

#[cfg(test)]
mod tests {
    use otlp_common::any_value::Value;
    use otlp_common::{AnyValue, KeyValue};

    use super::*;

    fn attr(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    fn has(tags: &TagSet, tag: &str) -> bool {
        tags.into_iter().any(|t| t.as_str() == tag)
    }

    #[test]
    fn origin_id_uses_container_id() {
        let attributes = vec![attr(CONTAINER_ID, Value::StringValue("container-123".into()))];

        assert_eq!(
            origin_id_from_attributes(&attributes).as_deref(),
            Some("container_id://container-123")
        );
    }

    #[test]
    fn origin_id_uses_pod_uid_when_container_id_is_absent() {
        let attributes = vec![attr(K8S_POD_UID, Value::StringValue("pod-123".into()))];

        assert_eq!(
            origin_id_from_attributes(&attributes).as_deref(),
            Some("kubernetes_pod_uid://pod-123")
        );
    }

    #[test]
    fn origin_id_prefers_container_id_over_pod_uid() {
        let attributes = vec![
            attr(K8S_POD_UID, Value::StringValue("pod-123".into())),
            attr(CONTAINER_ID, Value::StringValue("container-123".into())),
        ];

        assert_eq!(
            origin_id_from_attributes(&attributes).as_deref(),
            Some("container_id://container-123")
        );
    }

    #[test]
    fn origin_id_is_absent_without_supported_attributes() {
        let attributes = vec![attr("service.name", Value::StringValue("api".into()))];

        assert_eq!(origin_id_from_attributes(&attributes), None);
    }

    #[test]
    fn mapped_mode_emits_only_recognized_mappings() {
        let attributes = vec![
            attr("service.name", Value::StringValue("api".into())),
            attr("custom.resource.attribute", Value::StringValue("present".into())),
        ];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert!(has(&tags, "service:api"));
        assert!(!has(&tags, "service.name:api"));
        assert!(!has(&tags, "custom.resource.attribute:present"));
    }

    #[test]
    fn mapped_mode_maps_service_instance_id_and_environment_aliases() {
        let attributes = vec![
            attr("service.version", Value::StringValue("1.2.3".into())),
            attr("service.instance.id", Value::StringValue("instance-42".into())),
            attr("deployment.environment.name", Value::StringValue("production".into())),
            attr("deployment.environment", Value::StringValue("legacy".into())),
        ];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert!(has(&tags, "version:1.2.3"));
        assert!(has(&tags, "service.instance.id:instance-42"));
        assert!(has(&tags, "env:production"));
        assert!(has(&tags, "env:legacy"));
    }

    #[test]
    fn mapped_mode_maps_service_namespace() {
        let attributes = vec![attr(SERVICE_NAMESPACE, Value::StringValue("shop".into()))];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert!(has(&tags, "service.namespace:shop"));
    }

    #[test]
    fn mapped_mode_maps_k8s_node_name_to_kube_node() {
        let attributes = vec![attr(K8S_NODE_NAME, Value::StringValue("node-1".into()))];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert!(has(&tags, "kube_node:node-1"));
        assert!(!has(&tags, "k8s.node.name:node-1"));
    }

    #[test]
    fn mapped_mode_skips_empty_core_mapping_values() {
        let attributes = vec![
            attr("service.name", Value::StringValue(String::new())),
            attr("service.version", Value::StringValue(String::new())),
            attr("service.instance.id", Value::StringValue(String::new())),
            attr("service.namespace", Value::StringValue(String::new())),
            attr("deployment.environment.name", Value::StringValue(String::new())),
            attr("deployment.environment", Value::StringValue(String::new())),
        ];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert!(tags.is_empty());
    }

    #[test]
    fn all_mode_emits_scalar_types_and_preserves_mappings() {
        let attributes = vec![
            attr("service.name", Value::StringValue("api".into())),
            attr("custom.string", Value::StringValue("s".into())),
            attr("custom.bool", Value::BoolValue(true)),
            attr("custom.int", Value::IntValue(42)),
            attr("custom.double", Value::DoubleValue(1.5)),
        ];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::All);

        // Recognized mapping is preserved alongside the raw attribute.
        assert!(has(&tags, "service:api"));
        assert!(has(&tags, "service.name:api"));

        assert!(has(&tags, "custom.string:s"));
        assert!(has(&tags, "custom.bool:true"));
        assert!(has(&tags, "custom.int:42"));
        assert!(has(&tags, "custom.double:1.5"));
    }

    fn string(value: &str) -> AnyValue {
        AnyValue {
            value: Some(Value::StringValue(value.to_string())),
        }
    }

    fn unmapped_attributes_of_every_type() -> Vec<KeyValue> {
        vec![
            attr("custom.bytes", Value::BytesValue(vec![1, 2, 3])),
            attr(
                "custom.array",
                Value::ArrayValue(otlp_common::ArrayValue { values: vec![] }),
            ),
            attr(
                "custom.kvlist",
                Value::KvlistValue(otlp_common::KeyValueList { values: vec![] }),
            ),
            attr(
                "custom.list",
                Value::ArrayValue(otlp_common::ArrayValue {
                    values: vec![string("a"), string("b")],
                }),
            ),
            attr("custom.small", Value::DoubleValue(1e-7)),
            KeyValue {
                key: "custom.none".to_string(),
                value: None,
            },
            KeyValue {
                key: "custom.empty".to_string(),
                value: Some(AnyValue { value: None }),
            },
        ]
    }

    #[test]
    fn all_mode_writes_every_value_as_the_agent_does() {
        let tags = tags_from_attributes(&unmapped_attributes_of_every_type(), ResourceAttributeTagMode::All);

        assert_eq!(
            tag_strings(&tags),
            FastHashSet::from_iter([
                "custom.bytes:AQID",
                "custom.array:[]",
                "custom.kvlist:{}",
                r#"custom.list:["a","b"]"#,
                "custom.small:1e-7",
                "custom.none:n/a",
                "custom.empty:n/a",
            ])
        );
    }

    #[test]
    fn mapped_mode_skips_unmapped_attributes_of_every_type() {
        let tags = tags_from_attributes(&unmapped_attributes_of_every_type(), ResourceAttributeTagMode::Mapped);

        assert!(tags.is_empty());
    }

    #[test]
    fn all_mode_renders_empty_value_as_na() {
        let attributes = vec![attr("custom.empty", Value::StringValue(String::new()))];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::All);

        assert!(has(&tags, "custom.empty:n/a"));
    }

    #[test]
    fn repeats_keep_each_occurrence_of_a_tag() {
        let attributes = vec![
            attr(K8S_NAMESPACE_NAME, Value::StringValue("ns".into())),
            attr("kube_namespace", Value::StringValue("ns".into())),
        ];

        let tags = |tags: &SharedTagSet| tags.into_iter().map(|tag| tag.to_string()).collect::<Vec<_>>();
        let repeated = tags_from_attributes_with_repeats(&attributes, ResourceAttributeTagMode::Mapped);
        assert_eq!(tags(&repeated), ["kube_namespace:ns", "kube_namespace:ns"]);

        let unique = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped).into_shared();
        assert_eq!(tags(&unique), ["kube_namespace:ns"]);
    }

    #[test]
    fn mapped_mode_skips_empty_recognized_value() {
        let attributes = vec![attr("service.name", Value::StringValue(String::new()))];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert!(tags.is_empty());
    }

    fn tag_strings(tags: &TagSet) -> FastHashSet<&str> {
        tags.into_iter().map(|tag| tag.as_str()).collect()
    }

    #[test]
    fn mapped_mode_emits_an_empty_datadog_tag_for_an_empty_or_non_string_value() {
        // The Agent formats a Datadog-named key as `key + ":" + value.Str()` with no value check, and `Str()` is `""`
        // for every non-string value.
        let cases = [
            attr("env", Value::StringValue(String::new())),
            attr("kube_namespace", Value::IntValue(5)),
            attr("pod_name", Value::BoolValue(true)),
            attr("region", Value::DoubleValue(1.5)),
            attr("version", Value::BytesValue(vec![1, 2, 3])),
            attr("service", Value::ArrayValue(otlp_common::ArrayValue { values: vec![] })),
            attr(
                "os_name",
                Value::KvlistValue(otlp_common::KeyValueList { values: vec![] }),
            ),
            KeyValue {
                key: "cluster_name".to_string(),
                value: None,
            },
            KeyValue {
                key: "container_name".to_string(),
                value: Some(AnyValue { value: None }),
            },
        ];

        for attribute in cases {
            let expected = format!("{}:", attribute.key);
            let tags = tags_from_attributes(&[attribute], ResourceAttributeTagMode::Mapped);

            assert_eq!(tag_strings(&tags), FastHashSet::from_iter([expected.as_str()]));
        }
    }

    #[test]
    fn mapped_mode_emits_os_type_only_when_value_is_a_non_empty_string() {
        for (value, expected) in [
            (Value::StringValue(String::new()), None),
            (Value::IntValue(1), None),
            (Value::StringValue("linux".into()), Some("os.type:linux")),
        ] {
            let tags = tags_from_attributes(&[attr(OS_TYPE, value)], ResourceAttributeTagMode::Mapped);

            assert_eq!(tag_strings(&tags), FastHashSet::from_iter(expected));
        }
    }

    #[test]
    fn all_mode_emits_both_the_mapped_tag_and_the_raw_tag_for_valueless_attributes() {
        for (attribute, expected) in [
            (attr("env", Value::StringValue(String::new())), vec!["env:", "env:n/a"]),
            (
                attr("kube_namespace", Value::IntValue(5)),
                vec!["kube_namespace:", "kube_namespace:5"],
            ),
            (attr(OS_TYPE, Value::StringValue(String::new())), vec!["os.type:n/a"]),
        ] {
            let tags = tags_from_attributes(&[attribute], ResourceAttributeTagMode::All);

            assert_eq!(tag_strings(&tags), FastHashSet::from_iter(expected));
        }
    }

    #[test]
    fn mapped_mode_emits_empty_env_alongside_env_from_deployment_environment() {
        let attributes = vec![
            attr("env", Value::StringValue(String::new())),
            attr("deployment.environment", Value::StringValue("prod".into())),
        ];

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert_eq!(tag_strings(&tags), FastHashSet::from_iter(["env:", "env:prod"]));
    }

    fn process_attributes(
        executable_name: &str, executable_path: &str, command: &str, command_line: &str,
    ) -> Vec<KeyValue> {
        vec![
            attr(PROCESS_EXECUTABLE_NAME, Value::StringValue(executable_name.into())),
            attr(PROCESS_EXECUTABLE_PATH, Value::StringValue(executable_path.into())),
            attr(PROCESS_COMMAND, Value::StringValue(command.into())),
            attr(PROCESS_COMMAND_LINE, Value::StringValue(command_line.into())),
        ]
    }

    #[test]
    fn mapped_mode_emits_only_the_highest_priority_process_identifier() {
        let mut attributes =
            process_attributes("otelcol", "/usr/bin/otelcol", "otelcol", "otelcol --config config.yaml");
        attributes.extend([
            attr(PROCESS_PID, Value::IntValue(42)),
            attr(PROCESS_OWNER, Value::StringValue("agent".into())),
        ]);

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert_eq!(tags.len(), 1);
        assert!(has(&tags, "process.executable.name:otelcol"));
    }

    #[test]
    fn mapped_mode_falls_back_through_process_identifier_priority() {
        for (attributes, expected) in [
            (
                process_attributes("", "/usr/bin/otelcol", "otelcol", "otelcol --config config.yaml"),
                "process.executable.path:/usr/bin/otelcol",
            ),
            (
                process_attributes("", "", "otelcol", "otelcol --config config.yaml"),
                "process.command:otelcol",
            ),
            (
                process_attributes("", "", "", "otelcol --config config.yaml"),
                "process.command_line:otelcol --config config.yaml",
            ),
        ] {
            let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

            assert_eq!(tags.len(), 1);
            assert!(has(&tags, expected));
        }
    }

    #[test]
    fn mapped_mode_omits_empty_process_identifiers_and_non_identifier_process_attributes() {
        let mut attributes = process_attributes("", "", "", "");
        attributes.extend([
            attr(PROCESS_PID, Value::IntValue(42)),
            attr(PROCESS_OWNER, Value::StringValue("agent".into())),
        ]);

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::Mapped);

        assert!(tags.is_empty());
    }

    #[test]
    fn all_mode_preserves_raw_process_attributes() {
        let mut attributes =
            process_attributes("otelcol", "/usr/bin/otelcol", "otelcol", "otelcol --config config.yaml");
        attributes.extend([
            attr(PROCESS_PID, Value::IntValue(42)),
            attr(PROCESS_OWNER, Value::StringValue("agent".into())),
        ]);

        let tags = tags_from_attributes(&attributes, ResourceAttributeTagMode::All);

        assert!(has(&tags, "process.executable.name:otelcol"));
        assert!(has(&tags, "process.executable.path:/usr/bin/otelcol"));
        assert!(has(&tags, "process.command:otelcol"));
        assert!(has(&tags, "process.command_line:otelcol --config config.yaml"));
        assert!(has(&tags, "process.pid:42"));
        assert!(has(&tags, "process.owner:agent"));
    }
}
