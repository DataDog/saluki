//! A configurable, in-memory workload provider for tests.
//!
//! [`NoopWorkloadProvider`][super::NoopWorkloadProvider] can't be seeded with per-entity tags, so downstream test
//! suites (notably the DogStatsD source's origin and replay tests) previously hand-rolled their own
//! [`WorkloadProvider`] mocks. This provider replaces those copies with a single configurable implementation, exposed
//! behind the `test-util` feature so other crates can pull it in as a dev-dependency.

use std::collections::HashMap;

use saluki_common::collections::FastIndexMap;
use saluki_core::data_model::{
    origin::{ExternalData, OriginTagCardinality, RawOrigin},
    tags::{SharedTagSet, Tag, TagSet},
};
use stringtheory::MetaString;

use crate::{
    workload::{
        origin::{LocalData, ResolvedOrigin},
        EntityId,
    },
    WorkloadProvider,
};

/// Per-entity tags, split by cardinality level.
///
/// Tags are stored non-cumulatively -- each level holds only the tags that belong to *that* level -- but looked up
/// cumulatively, mirroring the live workload provider: `Low` returns `low`, `Orchestrator` returns
/// `low + orchestrator`, and `High` returns `low + orchestrator + high`.
#[derive(Default)]
struct EntityTags {
    low: SharedTagSet,
    orchestrator: SharedTagSet,
    high: SharedTagSet,
}

impl EntityTags {
    fn for_cardinality(&self, cardinality: OriginTagCardinality) -> Option<SharedTagSet> {
        let levels: &[&SharedTagSet] = match cardinality {
            OriginTagCardinality::None => return None,
            OriginTagCardinality::Low => &[&self.low],
            OriginTagCardinality::Orchestrator => &[&self.low, &self.orchestrator],
            OriginTagCardinality::High => &[&self.low, &self.orchestrator, &self.high],
        };

        let mut merged = SharedTagSet::default();
        for level in levels {
            merged.extend_from_shared(level);
        }
        (!merged.is_empty()).then_some(merged)
    }
}

/// A configurable, in-memory [`WorkloadProvider`] for use in tests.
///
/// Entities are seeded with per-cardinality tags and looked up cumulatively, matching the behavior of the live
/// workload provider. [`get_resolved_origin`][WorkloadProvider::get_resolved_origin] resolves the raw origin's process
/// ID, Local Data, and pod UID into entity IDs using the same rules as the production resolver; External Data is not
/// modeled (it requires the live external-data store) and always resolves to `None`.
///
/// [`get_container_id_for_origin`][WorkloadProvider::get_container_id_for_origin] follows the order of the production
/// resolver: the Local Data container ID, then the containers that `add_process_container`, `add_inode_container`, and
/// `add_external_data_container` map the process ID, the inode, and External Data to. An empty container ID counts as
/// not found.
#[derive(Default)]
pub struct TestWorkloadProvider {
    entities: HashMap<EntityId, EntityTags>,
    process_containers: HashMap<u32, MetaString>,
    inode_containers: HashMap<u64, MetaString>,
    external_data_containers: FastIndexMap<ExternalData, MetaString>,
}

impl TestWorkloadProvider {
    /// Creates an empty provider.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a provider with a single entity carrying the given low-cardinality tags.
    pub fn with_entity(entity_id: EntityId, low_tags: &[&str]) -> Self {
        let mut provider = Self::new();
        provider.add_entity(entity_id, low_tags);
        provider
    }

    /// Creates a provider with a single entity carrying the given per-cardinality tags.
    pub fn with_entity_cardinalities(entity_id: EntityId, low: &[&str], orchestrator: &[&str], high: &[&str]) -> Self {
        let mut provider = Self::new();
        provider.add_entity_cardinalities(entity_id, low, orchestrator, high);
        provider
    }

    /// Adds an entity carrying the given low-cardinality tags.
    pub fn add_entity(&mut self, entity_id: EntityId, low_tags: &[&str]) -> &mut Self {
        self.add_entity_cardinalities(entity_id, low_tags, &[], &[])
    }

    /// Adds an entity carrying the given per-cardinality tags.
    pub fn add_entity_cardinalities(
        &mut self, entity_id: EntityId, low: &[&str], orchestrator: &[&str], high: &[&str],
    ) -> &mut Self {
        self.entities.insert(
            entity_id,
            EntityTags {
                low: shared_tags(low),
                orchestrator: shared_tags(orchestrator),
                high: shared_tags(high),
            },
        );
        self
    }

    /// Adds an entity carrying the given prebuilt low-cardinality tag set.
    pub fn add_entity_shared_tags(&mut self, entity_id: EntityId, low_tags: SharedTagSet) -> &mut Self {
        self.entities.insert(
            entity_id,
            EntityTags {
                low: low_tags,
                ..Default::default()
            },
        );
        self
    }

    /// Maps a process ID to the container that runs it.
    pub fn add_process_container(&mut self, process_id: u32, container_id: &str) -> &mut Self {
        self.process_containers.insert(process_id, container_id.into());
        self
    }

    /// Maps a cgroup inode to the container that owns the cgroup.
    pub fn add_inode_container(&mut self, inode: u64, container_id: &str) -> &mut Self {
        self.inode_containers.insert(inode, container_id.into());
        self
    }

    /// Maps External Data (a pod UID and a container name) to its container.
    pub fn add_external_data_container(
        &mut self, pod_uid: &str, container_name: &str, container_id: &str,
    ) -> &mut Self {
        let external_data = ExternalData::new(pod_uid.into(), container_name.into());
        self.external_data_containers.insert(external_data, container_id.into());
        self
    }
}

impl WorkloadProvider for TestWorkloadProvider {
    fn get_tags_for_entity(&self, entity_id: &EntityId, cardinality: OriginTagCardinality) -> Option<SharedTagSet> {
        self.entities
            .get(entity_id)
            .and_then(|tags| tags.for_cardinality(cardinality))
    }

    fn get_resolved_origin(&self, origin: RawOrigin<'_>) -> Option<ResolvedOrigin> {
        // Mirror the production resolver: an empty origin resolves to nothing, and each populated component maps to its
        // corresponding entity ID. External Data resolution needs the live external-data store, so it's left unset.
        if origin.is_empty() {
            return None;
        }

        Some(ResolvedOrigin::from_parts(
            origin.cardinality(),
            origin.process_id().map(EntityId::ContainerPid),
            LocalData::from_raw(origin.local_data()),
            origin.pod_uid().and_then(EntityId::from_pod_uid),
            None,
        ))
    }

    fn get_container_id_for_origin(&self, origin: &RawOrigin<'_>) -> Option<MetaString> {
        let found = |container_id: Option<&MetaString>| container_id.filter(|id| !id.is_empty()).cloned();
        let local_data = origin.local_data();

        local_data
            .container_id()
            .map(MetaString::from)
            .or_else(|| found(origin.process_id().and_then(|pid| self.process_containers.get(&pid))))
            .or_else(|| found(local_data.inode().and_then(|inode| self.inode_containers.get(&inode))))
            .or_else(|| found(self.external_data_containers.get(origin.external_data()?)))
    }
}

fn shared_tags(tags: &[&str]) -> SharedTagSet {
    TagSet::from_iter(tags.iter().copied().map(Tag::from)).into_shared()
}
