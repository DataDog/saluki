//! The container of a tracer, and its tags.
//!
//! The trace-agent finds the container of a tracer as its ID provider does, and reads its tags from the tagger at high
//! cardinality. It reports them as the `_dd.tags.container` of the tracer's trace payloads and, hashed, as the
//! `Datadog-Container-Tags-Hash` of its `/info` response: the hash covers the tags that identify the service of the
//! container, so that a tracer can tell when its container's identity changes.

use std::sync::Arc;

use axum::extract::ConnectInfo;
use http::{HeaderMap, HeaderName, HeaderValue};
use saluki_core::data_model::origin::{OriginTagCardinality, RawOrigin};
use saluki_core::data_model::tags::SharedTagSet;
use saluki_env::workload::{EntityId, WorkloadProvider};
use saluki_io::net::ConnectionAddress;
use sha2::{Digest as _, Sha256};
use stringtheory::MetaString;

use super::{peer_process_id, CONTAINER_ID_HEADER, ENTITY_ID_HEADER};

/// Header carrying the hash of the tracer container's service tags.
pub(super) const CONTAINER_TAGS_HASH_HEADER: HeaderName = HeaderName::from_static("datadog-container-tags-hash");

/// Header a tracer sends its External Data in, which identifies its pod and container in Kubernetes.
const EXTERNAL_DATA_HEADER: HeaderName = HeaderName::from_static("datadog-external-env");

/// Tag keys that identify the service of a container (`serviceOriginTags`).
const SERVICE_ORIGIN_TAGS: &[&str] = &[
    "kube_deployment",
    "kube_cronjob",
    "kube_container_name",
    "kube_namespace",
    "kube_app_name",
    "kube_app_managed_by",
    "service",
    "short_image",
    "kube_cluster_name",
];

/// Joins tags with commas, as the trace-agent writes `_dd.tags.container`.
fn join_tags(tags: &SharedTagSet) -> MetaString {
    let mut joined = String::new();
    for tag in tags {
        if !joined.is_empty() {
            joined.push(',');
        }
        joined.push_str(tag.as_str());
    }
    MetaString::from(joined)
}

/// Resolves the container of a tracer and hashes its service tags.
#[derive(Clone, Default)]
pub(super) struct ContainerTagsHasher {
    workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>,
}

impl ContainerTagsHasher {
    pub(super) fn new(workload_provider: Option<Arc<dyn WorkloadProvider + Send + Sync>>) -> Self {
        Self { workload_provider }
    }

    /// Returns the `Datadog-Container-Tags-Hash` of the tracer that sent a request with `headers`, over `connection`.
    ///
    /// As in the trace-agent, a tracer whose container isn't found gets the hash of no tags.
    pub(super) fn header_value(
        &self, headers: &HeaderMap, connection: Option<&ConnectInfo<ConnectionAddress>>,
    ) -> HeaderValue {
        let tags = tracer_container_id(self.workload_provider.as_deref(), headers, connection)
            .and_then(|container_id| self.tags_for(&EntityId::Container(container_id)));
        let hash = hash_service_tags(tags.iter().flat_map(|tags| tags.into_iter()).map(|tag| tag.as_str()));
        HeaderValue::from_str(&hash).expect("a hex digest is a valid header value")
    }

    /// Returns the ID and the tags of the container of the tracer that sent a request with `headers`, over
    /// `connection`, as the trace-agent finds and tags it.
    ///
    /// The tags are empty when the container has none, or ADP runs without the core Agent.
    pub(super) fn container(
        &self, headers: &HeaderMap, connection: Option<&ConnectInfo<ConnectionAddress>>,
    ) -> Option<(MetaString, MetaString)> {
        let container_id = tracer_container_id(self.workload_provider.as_deref(), headers, connection)?;
        let tags = self.container_tags(&container_id);
        Some((container_id, tags))
    }

    /// Returns the tags of the container `container_id`, comma-joined as the trace-agent writes `_dd.tags.container`.
    ///
    /// Empty when the container has no tags, or ADP runs without the core Agent.
    pub(super) fn container_tags(&self, container_id: &MetaString) -> MetaString {
        self.tags_for(&EntityId::Container(container_id.clone()))
            .map(|tags| join_tags(&tags))
            .unwrap_or_default()
    }

    fn tags_for(&self, entity_id: &EntityId) -> Option<SharedTagSet> {
        self.workload_provider
            .as_ref()?
            .get_tags_for_entity(entity_id, OriginTagCardinality::High)
    }
}

/// Finds the container ID of the tracer, in the trace-agent's order: the container ID in its Local Data, its
/// `Datadog-Container-ID`, then the container of its origin: its process, its cgroup inode, then its External Data.
///
/// Without a workload provider, only the container IDs that the headers carry are found.
fn tracer_container_id(
    workload_provider: Option<&(dyn WorkloadProvider + Send + Sync)>, headers: &HeaderMap,
    connection: Option<&ConnectInfo<ConnectionAddress>>,
) -> Option<MetaString> {
    let header = |name: &HeaderName| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
    };
    let mut origin = RawOrigin::default();
    origin.set_local_data(header(&ENTITY_ID_HEADER));

    if let Some(container_id) = header(&CONTAINER_ID_HEADER) {
        return Some(origin.local_data().container_id().unwrap_or(container_id).into());
    }

    let Some(workload_provider) = workload_provider else {
        return origin.local_data().container_id().map(MetaString::from);
    };
    origin.set_external_data(header(&EXTERNAL_DATA_HEADER));
    if let Some(process_id) = peer_process_id(connection) {
        origin.set_process_id(process_id);
    }
    workload_provider.get_container_id_for_origin(&origin)
}

/// Hashes the service tags among `tags`, as the trace-agent's `computeContainerTagsHash` does: the `key:value` tags
/// whose key identifies a service, sorted and joined with commas, in hexadecimal SHA-256.
fn hash_service_tags<'a>(tags: impl IntoIterator<Item = &'a str>) -> String {
    let mut service_tags: Vec<&str> = tags
        .into_iter()
        .filter(|tag| {
            tag.split_once(':')
                .is_some_and(|(key, _)| SERVICE_ORIGIN_TAGS.contains(&key))
        })
        .collect();
    service_tags.sort_unstable();
    faster_hex::hex_string(&Sha256::digest(service_tags.join(",").as_bytes()))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use saluki_core::data_model::tags::{SharedTagSet, Tag, TagSet};
    use saluki_env::workload::origin::ResolvedOrigin;
    use saluki_io::net::ProcessCredentials;

    use super::*;

    /// The hash of no tags.
    const EMPTY_HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn hashes_the_sorted_service_tags_only() {
        assert_eq!(hash_service_tags([]), EMPTY_HASH);

        let tags = [
            "service:web",
            "kube_namespace:prod",
            "env:prod",
            "short_image:nginx",
            "service",
        ];
        let expected = faster_hex::hex_string(&Sha256::digest(b"kube_namespace:prod,service:web,short_image:nginx"));
        assert_eq!(hash_service_tags(tags), expected);
    }

    /// What the workload provider saw of an origin: its Local Data, process ID, and External Data.
    type SeenOrigin = (String, Option<u32>, Option<String>);

    /// A workload provider that knows the tags of one container, which process 7, inode 42, and any External Data
    /// belong to. It records the origins it resolves and counts the tag lookups.
    #[derive(Default)]
    struct Workload {
        origins: Mutex<Vec<SeenOrigin>>,
        tag_lookups: Mutex<usize>,
    }

    impl Workload {
        fn origins(&self) -> Vec<SeenOrigin> {
            std::mem::take(&mut self.origins.lock().unwrap())
        }
    }

    impl WorkloadProvider for Workload {
        fn get_tags_for_entity(&self, entity_id: &EntityId, _: OriginTagCardinality) -> Option<SharedTagSet> {
            *self.tag_lookups.lock().unwrap() += 1;
            match entity_id {
                EntityId::Container(id) if &**id == "known" => {
                    let mut tags = TagSet::default();
                    tags.insert_tag(Tag::from("service:web"));
                    tags.insert_tag(Tag::from("container_id:known"));
                    Some(tags.into_shared())
                }
                _ => None,
            }
        }

        fn get_resolved_origin(&self, _: RawOrigin<'_>) -> Option<ResolvedOrigin> {
            None
        }

        fn get_container_id_for_origin(&self, origin: &RawOrigin<'_>) -> Option<MetaString> {
            self.origins.lock().unwrap().push((
                origin.local_data().to_string(),
                origin.process_id(),
                origin.external_data().map(|external_data| external_data.to_string()),
            ));
            let known = origin.process_id() == Some(7)
                || origin.local_data().inode() == Some(42)
                || origin.external_data().is_some();
            known.then(|| MetaString::from_static("known"))
        }
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    HeaderValue::from_str(value).unwrap(),
                )
            })
            .collect()
    }

    fn unix_peer(pid: i32) -> ConnectInfo<ConnectionAddress> {
        ConnectInfo(ProcessCredentials { pid, uid: 0, gid: 0 }.into())
    }

    #[test]
    fn container_headers_come_before_the_origin() {
        let workload = Workload::default();
        let find = |pairs: &[(&str, &str)]| {
            tracer_container_id(Some(&workload), &headers(pairs), Some(&unix_peer(7))).map(|id| id.to_string())
        };

        // The container ID of the Local Data wins over `Datadog-Container-ID`, which wins over the rest of the origin.
        let local_data_and_header = [
            ("Datadog-Entity-ID", "ci-local,in-42"),
            ("Datadog-Container-ID", "header"),
        ];
        assert_eq!(find(&local_data_and_header).as_deref(), Some("local"));
        assert_eq!(
            find(&[("Datadog-Entity-ID", "in-42"), ("Datadog-Container-ID", "header")]).as_deref(),
            Some("header")
        );
        assert_eq!(
            find(&[("Datadog-Entity-ID", "ci-"), ("Datadog-Container-ID", "header")]).as_deref(),
            Some("header")
        );
        assert!(workload.origins().is_empty());
    }

    #[test]
    fn the_rest_of_the_origin_goes_to_the_workload_provider() {
        let workload = Workload::default();
        let headers = headers(&[
            ("Datadog-Entity-ID", "in-43"),
            ("Datadog-External-Env", "it-false,cn-app,pu-1234"),
        ]);

        let found = tracer_container_id(Some(&workload), &headers, Some(&unix_peer(8)));

        assert_eq!(found.as_deref(), Some("known"));
        assert_eq!(
            workload.origins(),
            vec![("in-43".to_string(), Some(8), Some("pu-1234,cn-app".to_string()))]
        );
        assert_eq!(tracer_container_id(Some(&workload), &HeaderMap::new(), None), None);
    }

    #[test]
    fn hashes_the_tags_of_the_tracer_container_or_none() {
        let workload = Arc::new(Workload::default());
        let hasher = ContainerTagsHasher::new(Some(workload.clone()));
        let expected = faster_hex::hex_string(&Sha256::digest(b"service:web"));

        let found = hasher.header_value(&headers(&[("Datadog-Container-ID", "known")]), None);
        assert_eq!(found, expected.as_str());

        // A container found from its cgroup inode costs one tag lookup.
        *workload.tag_lookups.lock().unwrap() = 0;
        let found = hasher.header_value(&headers(&[("Datadog-Entity-ID", "in-42")]), None);
        assert_eq!(found, expected.as_str());
        assert_eq!(*workload.tag_lookups.lock().unwrap(), 1);

        let not_found = hasher.header_value(&headers(&[("Datadog-Container-ID", "unknown")]), None);
        assert_eq!(not_found, EMPTY_HASH);

        let unresolved = hasher.header_value(&headers(&[("Datadog-Entity-ID", "in-43")]), Some(&unix_peer(8)));
        assert_eq!(unresolved, EMPTY_HASH);

        let standalone =
            ContainerTagsHasher::default().header_value(&headers(&[("Datadog-Container-ID", "known")]), None);
        assert_eq!(standalone, EMPTY_HASH);
    }
}
