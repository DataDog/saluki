use std::sync::Arc;

use opentelemetry_semantic_conventions::resource::{
    AWS_ECS_TASK_ARN, CONTAINER_ID, K8S_CONTAINER_NAME, K8S_DEPLOYMENT_NAME, K8S_NAMESPACE_NAME, K8S_NODE_NAME,
    K8S_POD_UID, OCI_MANIFEST_DIGEST, PROCESS_PID,
};
use otlp_protos::opentelemetry::proto::common::v1::{self as otlp_common, any_value::Value};
use saluki_common::collections::FastHashSet;
use saluki_core::data_model::{
    origin::{OriginTagCardinality, RawOrigin},
    tags::{SharedTagSet, TagSet},
};
use saluki_env::{workload::EntityId, WorkloadProvider};
use stringtheory::MetaString;
use tracing::trace;

use super::util::{KEY_DATADOG_CONTAINER_CGROUP_INODE, KEY_DATADOG_CONTAINER_ID};

/// Recognized OTLP resource attributes used for entity tag resolution.
#[derive(Default)]
struct OtlpResourceAttributes<'a> {
    container_id: Option<&'a str>,
    datadog_container_id: Option<&'a str>,
    oci_manifest_digest: Option<&'a str>,
    ecs_task_arn: Option<&'a str>,
    k8s_container_name: Option<&'a str>,
    k8s_deployment_name: Option<&'a str>,
    k8s_namespace_name: Option<&'a str>,
    k8s_node_name: Option<&'a str>,
    k8s_pod_uid: Option<&'a str>,
    process_pid: Option<i64>,
    cgroup_inode: Option<i64>,
}

impl<'a> OtlpResourceAttributes<'a> {
    /// Extracts the recognized attributes.
    ///
    /// `honor_datadog_container_id` sets whether a non-empty `datadog.container_id` replaces `container.id`.
    fn from_attributes(attributes: &'a [otlp_common::KeyValue], honor_datadog_container_id: bool) -> Self {
        let mut extracted = Self::default();

        for attribute in attributes {
            let Some(value) = attribute.value.as_ref().and_then(|value| value.value.as_ref()) else {
                continue;
            };

            match (attribute.key.as_str(), value) {
                (CONTAINER_ID, Value::StringValue(value)) => extracted.container_id = Some(value),
                (KEY_DATADOG_CONTAINER_ID, Value::StringValue(value)) => extracted.datadog_container_id = Some(value),
                (OCI_MANIFEST_DIGEST, Value::StringValue(value)) => extracted.oci_manifest_digest = Some(value),
                (AWS_ECS_TASK_ARN, Value::StringValue(value)) => extracted.ecs_task_arn = Some(value),
                (K8S_CONTAINER_NAME, Value::StringValue(value)) => extracted.k8s_container_name = Some(value),
                (K8S_DEPLOYMENT_NAME, Value::StringValue(value)) => extracted.k8s_deployment_name = Some(value),
                (K8S_NAMESPACE_NAME, Value::StringValue(value)) => extracted.k8s_namespace_name = Some(value),
                (K8S_NODE_NAME, Value::StringValue(value)) => extracted.k8s_node_name = Some(value),
                (K8S_POD_UID, Value::StringValue(value)) => extracted.k8s_pod_uid = Some(value),
                (PROCESS_PID, Value::IntValue(value)) => extracted.process_pid = Some(*value),
                (KEY_DATADOG_CONTAINER_CGROUP_INODE, Value::IntValue(value)) => extracted.cgroup_inode = Some(*value),
                _ => {}
            }
        }

        // A non-empty Datadog alias wins over the semantic convention. An empty alias must not shadow a valid
        // `container.id`.
        if honor_datadog_container_id {
            if let Some(alias) = extracted.datadog_container_id.filter(|value| !value.is_empty()) {
                extracted.container_id = Some(alias);
            }
        }

        extracted
    }
}

#[derive(Clone)]
pub struct OtlpOriginTagResolver {
    workload_provider: Arc<dyn WorkloadProvider + Send + Sync>,
}

impl OtlpOriginTagResolver {
    pub fn new(workload_provider: Arc<dyn WorkloadProvider + Send + Sync>) -> Self {
        Self { workload_provider }
    }

    /// Resolves entity and global tags for one OTLP metrics resource by entity precedence.
    ///
    /// A non-empty `datadog.container_id` attribute replaces `container.id`.
    pub fn resolve_resource_tags(
        &self, attributes: &[otlp_common::KeyValue], tag_cardinality: OriginTagCardinality,
    ) -> SharedTagSet {
        self.resolve_resource_tags_inner(attributes, tag_cardinality, true)
    }

    /// Resolves entity and global tags for one OTLP traces resource by entity precedence.
    ///
    /// Unlike [`resolve_resource_tags`](Self::resolve_resource_tags), this method ignores `datadog.container_id` and
    /// identifies the container by `container.id` only, as the trace payload does.
    pub fn resolve_trace_resource_tags(
        &self, attributes: &[otlp_common::KeyValue], tag_cardinality: OriginTagCardinality,
    ) -> SharedTagSet {
        self.resolve_resource_tags_inner(attributes, tag_cardinality, false)
    }

    fn resolve_resource_tags_inner(
        &self, attributes: &[otlp_common::KeyValue], tag_cardinality: OriginTagCardinality,
        honor_datadog_container_id: bool,
    ) -> SharedTagSet {
        if tag_cardinality == OriginTagCardinality::None {
            return SharedTagSet::default();
        }

        let attributes = OtlpResourceAttributes::from_attributes(attributes, honor_datadog_container_id);
        let container_entity = self.container_entity_from_attributes(&attributes, tag_cardinality);
        let entity_ids = container_entity
            .into_iter()
            .chain(entity_ids_from_attributes(&attributes));
        self.resolve_ordered_tags(entity_ids, tag_cardinality).into_shared()
    }

    /// Resolves the tags of `entity_ids` in order, and then the global tags.
    ///
    /// Only the first tag with a key counts. A tag without a `:`, or with an empty key or value, doesn't count.
    pub fn resolve_ordered_tags(
        &self, entity_ids: impl IntoIterator<Item = EntityId>, tag_cardinality: OriginTagCardinality,
    ) -> TagSet {
        let mut tags = TagSet::default();
        let mut written_keys = FastHashSet::default();
        for entity_id in entity_ids.into_iter().chain([EntityId::Global]) {
            self.collect_tags_for_entity(entity_id, tag_cardinality, &mut written_keys, &mut tags);
        }
        tags
    }

    fn container_entity_from_attributes(
        &self, attributes: &OtlpResourceAttributes<'_>, tag_cardinality: OriginTagCardinality,
    ) -> Option<EntityId> {
        if let Some(container_id) = attributes.container_id.filter(|value| !value.is_empty()) {
            return Some(EntityId::Container(container_id.into()));
        }
        self.container_entity_from_origin(attributes, tag_cardinality)
    }

    /// Gets the container ID of a raw origin from the workload provider.
    pub fn container_id_for_origin(&self, origin: &RawOrigin<'_>) -> Option<MetaString> {
        self.workload_provider.get_container_id_for_origin(origin)
    }

    // TODO(#3637, #3638): traces and metrics still find the container here, only when it has tags, and never write
    // `container.id`. Logs detect it with `inject_container_id`, as the Agent does for every signal.
    fn container_entity_from_origin(
        &self, attributes: &OtlpResourceAttributes<'_>, tag_cardinality: OriginTagCardinality,
    ) -> Option<EntityId> {
        let mut fallback_entities = Vec::with_capacity(3);
        if let Some(process_id) = attributes
            .process_pid
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value != 0)
        {
            fallback_entities.push(EntityId::ContainerPid(process_id));
        }
        if let Some(cgroup_inode) = attributes
            .cgroup_inode
            .and_then(|value| u64::try_from(value).ok())
            .filter(|value| *value != 0)
        {
            fallback_entities.push(EntityId::ContainerInode(cgroup_inode));
        }
        if let Some(container_entity) = self.container_entity_from_external_data(attributes) {
            fallback_entities.push(container_entity);
        }

        fallback_entities.into_iter().find(|entity_id| {
            self.workload_provider
                .get_tags_for_entity(entity_id, tag_cardinality)
                .is_some_and(|tags| !tags.is_empty())
        })
    }

    fn container_entity_from_external_data(&self, attributes: &OtlpResourceAttributes<'_>) -> Option<EntityId> {
        let pod_uid = attributes.k8s_pod_uid?;
        let container_name = attributes.k8s_container_name?;
        let external_data = format!("pu-{pod_uid},cn-{container_name}");

        let mut origin = RawOrigin::default();
        origin.set_external_data(external_data.as_str());
        self.workload_provider.get_resolved_origin(origin).and_then(|origin| {
            origin
                .resolved_external_data()
                .map(|external_data| external_data.container_entity_id().clone())
        })
    }

    fn collect_tags_for_entity(
        &self, entity_id: EntityId, tag_cardinality: OriginTagCardinality, written_keys: &mut FastHashSet<String>,
        tags: &mut TagSet,
    ) {
        let Some(entity_tags) = self.workload_provider.get_tags_for_entity(&entity_id, tag_cardinality) else {
            trace!(
                ?entity_id,
                cardinality = tag_cardinality.as_str(),
                "No tags found for entity."
            );
            return;
        };

        for tag in &entity_tags {
            let Some((key, value)) = tag.as_str().split_once(':') else {
                continue;
            };
            if key.is_empty() || value.is_empty() || !written_keys.insert(key.to_owned()) {
                continue;
            }
            // Each key appears once, so the tags are unique, and `extend` doesn't need to look for duplicates as
            // `insert_tag` does.
            tags.extend([tag.clone()]);
        }
    }
}

fn entity_ids_from_attributes(attributes: &OtlpResourceAttributes<'_>) -> Vec<EntityId> {
    let mut entity_ids = Vec::with_capacity(7);

    if let Some(oci_manifest_digest) = attributes.oci_manifest_digest {
        if let Some((_, digest)) = oci_manifest_digest.split_once("@sha256:") {
            entity_ids.push(EntityId::ContainerImageMetadata(format!("sha256:{digest}").into()));
        }
    }
    if let Some(ecs_task_arn) = attributes.ecs_task_arn {
        entity_ids.push(EntityId::EcsTask(ecs_task_arn.into()));
    }
    if let (Some(deployment), Some(namespace)) = (attributes.k8s_deployment_name, attributes.k8s_namespace_name) {
        entity_ids.push(EntityId::KubernetesDeployment(
            format!("{namespace}/{deployment}").into(),
        ));
    }
    if let Some(namespace) = attributes.k8s_namespace_name {
        entity_ids.push(EntityId::KubernetesMetadata(format!("/namespaces//{namespace}").into()));
    }
    if let Some(node_name) = attributes.k8s_node_name {
        entity_ids.push(EntityId::KubernetesNode(node_name.into()));
    }
    if let Some(pod_uid) = attributes.k8s_pod_uid {
        if let Some(entity_id) = EntityId::from_pod_uid(pod_uid) {
            entity_ids.push(entity_id);
        }
    }
    if let Some(process_id) = attributes.process_pid {
        entity_ids.push(EntityId::Process(MetaString::from(process_id.to_string())));
    }

    entity_ids
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use otlp_common::{any_value::Value, AnyValue, KeyValue};
    use saluki_env::workload::providers::TestWorkloadProvider;

    use super::*;

    fn attribute(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    fn tags(tags: SharedTagSet) -> Vec<String> {
        let mut tags = tags.into_iter().map(|tag| tag.as_str().to_owned()).collect::<Vec<_>>();
        tags.sort();
        tags
    }

    struct ExternalDataWorkloadProvider {
        tags: TestWorkloadProvider,
    }

    impl WorkloadProvider for ExternalDataWorkloadProvider {
        fn get_tags_for_entity(&self, entity_id: &EntityId, cardinality: OriginTagCardinality) -> Option<SharedTagSet> {
            self.tags.get_tags_for_entity(entity_id, cardinality)
        }

        fn get_resolved_origin(&self, origin: RawOrigin<'_>) -> Option<saluki_env::workload::origin::ResolvedOrigin> {
            (!origin.is_empty()).then(|| {
                saluki_env::workload::origin::ResolvedOrigin::from_parts(
                    origin.cardinality(),
                    origin.process_id().map(EntityId::ContainerPid),
                    saluki_env::workload::origin::LocalData::from_raw(origin.local_data()),
                    origin.pod_uid().and_then(EntityId::from_pod_uid),
                    Some(saluki_env::workload::origin::ResolvedExternalData::new(
                        EntityId::PodUid("pod-1".into()),
                        EntityId::Container("external-container".into()),
                    )),
                )
            })
        }
    }

    #[test]
    fn resolves_the_datadog_container_id_alias_for_resource_tags() {
        // The alias wins over the semantic convention regardless of attribute order.
        for resource in [
            vec![
                attribute(KEY_DATADOG_CONTAINER_ID, Value::StringValue("alias-id".into())),
                attribute(CONTAINER_ID, Value::StringValue("semconv-id".into())),
            ],
            vec![
                attribute(CONTAINER_ID, Value::StringValue("semconv-id".into())),
                attribute(KEY_DATADOG_CONTAINER_ID, Value::StringValue("alias-id".into())),
            ],
        ] {
            let mut provider = TestWorkloadProvider::new();
            provider
                .add_entity(EntityId::Container("alias-id".into()), &["container:alias"])
                .add_entity(EntityId::Container("semconv-id".into()), &["container:semconv"]);
            let resolver = OtlpOriginTagResolver::new(Arc::new(provider));

            assert_eq!(
                tags(resolver.resolve_resource_tags(&resource, OriginTagCardinality::Low)),
                vec!["container:alias"]
            );
        }
    }

    #[test]
    fn trace_resource_tags_ignore_the_datadog_container_id_alias() {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_entity(EntityId::Container("container-a".into()), &["container:a"])
            .add_entity(EntityId::Container("container-b".into()), &["container:b"]);
        let resolver = OtlpOriginTagResolver::new(Arc::new(provider));

        // With conflicting ids, `container.id` wins regardless of attribute order.
        for resource in [
            vec![
                attribute(CONTAINER_ID, Value::StringValue("container-a".into())),
                attribute(KEY_DATADOG_CONTAINER_ID, Value::StringValue("container-b".into())),
            ],
            vec![
                attribute(KEY_DATADOG_CONTAINER_ID, Value::StringValue("container-b".into())),
                attribute(CONTAINER_ID, Value::StringValue("container-a".into())),
            ],
        ] {
            assert_eq!(
                tags(resolver.resolve_trace_resource_tags(&resource, OriginTagCardinality::Low)),
                vec!["container:a"]
            );
            // Metrics and logs keep honoring the alias for the same resource.
            assert_eq!(
                tags(resolver.resolve_resource_tags(&resource, OriginTagCardinality::Low)),
                vec!["container:b"]
            );
        }

        // The alias alone doesn't identify a container for traces.
        let alias_only = vec![attribute(
            KEY_DATADOG_CONTAINER_ID,
            Value::StringValue("container-b".into()),
        )];
        assert!(tags(resolver.resolve_trace_resource_tags(&alias_only, OriginTagCardinality::Low)).is_empty());
        assert_eq!(
            tags(resolver.resolve_resource_tags(&alias_only, OriginTagCardinality::Low)),
            vec!["container:b"]
        );
    }

    #[test]
    fn an_empty_datadog_container_id_alias_does_not_shadow_the_semantic_convention() {
        for resource in [
            vec![
                attribute(KEY_DATADOG_CONTAINER_ID, Value::StringValue(String::new())),
                attribute(CONTAINER_ID, Value::StringValue("semconv-id".into())),
            ],
            vec![
                attribute(CONTAINER_ID, Value::StringValue("semconv-id".into())),
                attribute(KEY_DATADOG_CONTAINER_ID, Value::StringValue(String::new())),
            ],
        ] {
            let mut provider = TestWorkloadProvider::new();
            provider.add_entity(EntityId::Container("semconv-id".into()), &["container:semconv"]);
            let resolver = OtlpOriginTagResolver::new(Arc::new(provider));

            assert_eq!(
                tags(resolver.resolve_resource_tags(&resource, OriginTagCardinality::Low)),
                vec!["container:semconv"]
            );
        }
    }

    #[test]
    fn resolves_all_resource_entities_in_core_order_and_merges_global_tags_last() {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_entity(
                EntityId::Container("container-id".into()),
                &["service:container", "container:present"],
            )
            .add_entity(
                EntityId::ContainerImageMetadata("sha256:digest".into()),
                &["service:image", "image:present"],
            )
            .add_entity(EntityId::EcsTask("task-arn".into()), &["task:present"])
            .add_entity(
                EntityId::KubernetesDeployment("default/api".into()),
                &["deployment:present"],
            )
            .add_entity(
                EntityId::KubernetesMetadata("/namespaces//default".into()),
                &["namespace:present"],
            )
            .add_entity(EntityId::KubernetesNode("node-1".into()), &["node:present"])
            .add_entity(EntityId::PodUid("pod-1".into()), &["pod:present"])
            .add_entity(EntityId::Process("42".into()), &["process:present"])
            .add_entity(EntityId::Global, &["service:global", "global:present"]);
        let resolver = OtlpOriginTagResolver::new(Arc::new(provider));

        let resource = vec![
            attribute(CONTAINER_ID, Value::StringValue("container-id".into())),
            attribute(OCI_MANIFEST_DIGEST, Value::StringValue("image@sha256:digest".into())),
            attribute(AWS_ECS_TASK_ARN, Value::StringValue("task-arn".into())),
            attribute(K8S_DEPLOYMENT_NAME, Value::StringValue("api".into())),
            attribute(K8S_NAMESPACE_NAME, Value::StringValue("default".into())),
            attribute(K8S_NODE_NAME, Value::StringValue("node-1".into())),
            attribute(K8S_POD_UID, Value::StringValue("pod-1".into())),
            attribute(PROCESS_PID, Value::IntValue(42)),
        ];

        assert_eq!(
            tags(resolver.resolve_resource_tags(&resource, OriginTagCardinality::Low)),
            vec![
                "container:present",
                "deployment:present",
                "global:present",
                "image:present",
                "namespace:present",
                "node:present",
                "pod:present",
                "process:present",
                "service:container",
                "task:present",
            ]
        );
    }

    #[test]
    fn falls_back_from_process_id_to_container_tags_before_other_entities() {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_entity(EntityId::ContainerPid(42), &["service:container", "container:present"])
            .add_entity(EntityId::Process("42".into()), &["service:process", "process:present"]);
        let resolver = OtlpOriginTagResolver::new(Arc::new(provider));
        let resource = vec![attribute(PROCESS_PID, Value::IntValue(42))];

        assert_eq!(
            tags(resolver.resolve_resource_tags(&resource, OriginTagCardinality::Low)),
            vec!["container:present", "process:present", "service:container"]
        );
    }

    #[test]
    fn falls_back_from_cgroup_inode_to_container_tags() {
        let provider = TestWorkloadProvider::with_entity(
            EntityId::ContainerInode(123),
            &["service:container", "container:present"],
        );
        let resolver = OtlpOriginTagResolver::new(Arc::new(provider));
        let resource = vec![attribute(KEY_DATADOG_CONTAINER_CGROUP_INODE, Value::IntValue(123))];

        assert_eq!(
            tags(resolver.resolve_resource_tags(&resource, OriginTagCardinality::Low)),
            vec!["container:present", "service:container"]
        );
    }

    #[test]
    fn falls_back_from_pod_uid_and_container_name_to_container_tags() {
        let provider = ExternalDataWorkloadProvider {
            tags: TestWorkloadProvider::with_entity(
                EntityId::Container("external-container".into()),
                &["service:container", "container:present"],
            ),
        };
        let resolver = OtlpOriginTagResolver::new(Arc::new(provider));
        let resource = vec![
            attribute(K8S_POD_UID, Value::StringValue("pod-1".into())),
            attribute(K8S_CONTAINER_NAME, Value::StringValue("app".into())),
        ];

        assert_eq!(
            tags(resolver.resolve_resource_tags(&resource, OriginTagCardinality::Low)),
            vec!["container:present", "service:container"]
        );
    }

    #[test]
    fn uses_the_requested_tag_cardinality() {
        let provider = TestWorkloadProvider::with_entity_cardinalities(
            EntityId::Global,
            &["low:present"],
            &["orchestrator:present"],
            &["high:present"],
        );
        let resolver = OtlpOriginTagResolver::new(Arc::new(provider));

        assert_eq!(
            tags(resolver.resolve_resource_tags(&[], OriginTagCardinality::Low)),
            vec!["low:present"]
        );
        assert_eq!(
            tags(resolver.resolve_resource_tags(&[], OriginTagCardinality::High)),
            vec!["high:present", "low:present", "orchestrator:present"]
        );
        assert!(resolver
            .resolve_resource_tags(&[], OriginTagCardinality::None)
            .is_empty());
    }
}
