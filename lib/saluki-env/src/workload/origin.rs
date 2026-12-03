//! Origin detection and resolution.

use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use saluki_common::hash::hash_single_fast;
use saluki_core::{
    cache::{Cache, CacheBuilder},
    data_model::origin::{OriginTagCardinality, RawExternalData, RawLocalData, RawOrigin},
};
use tracing::trace;

use super::stores::ExternalDataStoreResolver;
use crate::workload::EntityId;

// SAFETY: This number is obviously non-zero.
const DEFAULT_ORIGIN_CACHE_ITEM_LIMIT: NonZeroUsize = NonZeroUsize::new(500_000).unwrap();
const DEFAULT_ORIGIN_CACHE_ITEM_TIME_TO_IDLE: Duration = Duration::from_secs(30);

/// A resolved External Data entry.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ResolvedExternalData {
    pod_entity_id: EntityId,
    container_entity_id: EntityId,
}

impl ResolvedExternalData {
    /// Creates a new `ResolvedExternalData` from the given pod and container entity IDs.
    pub fn new(pod_entity_id: EntityId, container_entity_id: EntityId) -> Self {
        Self {
            pod_entity_id,
            container_entity_id,
        }
    }

    /// Returns a reference to the pod entity ID.
    pub fn pod_entity_id(&self) -> &EntityId {
        &self.pod_entity_id
    }

    /// Returns a reference to the container entity ID.
    pub fn container_entity_id(&self) -> &EntityId {
        &self.container_entity_id
    }
}

/// The Local Data of an origin, as entity IDs.
///
/// This is the owned form of [`RawLocalData`].
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct LocalData {
    container_id: Option<EntityId>,
    container_inode: Option<EntityId>,
}

impl LocalData {
    /// Creates a `LocalData` from the given raw Local Data.
    ///
    /// If the raw Local Data is empty, `None` is returned.
    pub fn from_raw(raw: RawLocalData<'_>) -> Option<Self> {
        (!raw.is_empty()).then(|| Self {
            container_id: raw
                .container_id()
                .map(|container_id| EntityId::Container(container_id.into())),
            container_inode: raw.inode().map(EntityId::ContainerInode),
        })
    }

    /// Returns the container entity ID.
    pub fn container_id(&self) -> Option<&EntityId> {
        self.container_id.as_ref()
    }

    /// Returns the container inode entity ID.
    pub fn container_inode(&self) -> Option<&EntityId> {
        self.container_inode.as_ref()
    }

    /// Returns the entity ID that identifies the container.
    ///
    /// This is the container entity ID if there is one, and otherwise the container inode entity ID.
    pub fn container(&self) -> Option<&EntityId> {
        self.container_id().or_else(|| self.container_inode())
    }
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
struct ResolvedOriginInner {
    cardinality: Option<OriginTagCardinality>,
    process_id: Option<EntityId>,
    local_data: Option<LocalData>,
    pod_uid: Option<EntityId>,
    resolved_external_data: Option<ResolvedExternalData>,
    external_data_pod_uid: Option<EntityId>,
}

/// An resolved representation of `RawOrigin<'a>`
///
/// This representation is used to store the pre-calculated entity IDs derived from a borrowed `RawOrigin<'a>` in order
/// to speed the lookup of origin tags attached to each individual entity ID that comprises an origin.
///
/// This type can be cheaply cloned and shared across threads.
#[derive(Clone, Debug, Hash, Eq, PartialEq)]
pub struct ResolvedOrigin {
    inner: Arc<ResolvedOriginInner>,
}

impl ResolvedOrigin {
    /// Creates a new `ResolvedOrigin` from the given parts.
    pub fn from_parts(
        cardinality: Option<OriginTagCardinality>, process_id: Option<EntityId>, local_data: Option<LocalData>,
        pod_uid: Option<EntityId>, resolved_external_data: Option<ResolvedExternalData>,
    ) -> Self {
        Self {
            inner: Arc::new(ResolvedOriginInner {
                cardinality,
                process_id,
                local_data,
                pod_uid,
                resolved_external_data,
                external_data_pod_uid: None,
            }),
        }
    }

    /// Sets the pod that the origin's External Data names, which is known even when the External Data does not
    /// resolve to a container.
    pub fn with_external_data_pod_uid(mut self, external_data_pod_uid: Option<EntityId>) -> Self {
        Arc::make_mut(&mut self.inner).external_data_pod_uid = external_data_pod_uid;
        self
    }

    /// Returns the cardinality of the origin.
    pub fn cardinality(&self) -> Option<OriginTagCardinality> {
        self.inner.cardinality
    }

    /// Returns the process ID of the origin.
    pub fn process_id(&self) -> Option<&EntityId> {
        self.inner.process_id.as_ref()
    }

    /// Returns the Local Data of the origin.
    pub fn local_data(&self) -> Option<&LocalData> {
        self.inner.local_data.as_ref()
    }

    /// Returns the pod UID of the origin.
    pub fn pod_uid(&self) -> Option<&EntityId> {
        self.inner.pod_uid.as_ref()
    }

    /// Returns the resolved External Data of the origin.
    pub fn resolved_external_data(&self) -> Option<&ResolvedExternalData> {
        self.inner.resolved_external_data.as_ref()
    }

    /// Returns the pod that the origin's External Data names: the pod of the resolved External Data, or else the pod
    /// UID in the External Data itself.
    pub fn external_data_pod_uid(&self) -> Option<&EntityId> {
        self.inner
            .resolved_external_data
            .as_ref()
            .map(ResolvedExternalData::pod_entity_id)
            .or(self.inner.external_data_pod_uid.as_ref())
    }

    /// Replaces the resolved External Data of the origin.
    fn with_resolved_external_data(mut self, resolved_external_data: Option<ResolvedExternalData>) -> Self {
        Arc::make_mut(&mut self.inner).resolved_external_data = resolved_external_data;
        self
    }
}

/// Resolves and tracks origins.
#[derive(Clone)]
pub struct OriginResolver {
    ed_resolver: ExternalDataStoreResolver,
    origin_cache: Cache<u64, ResolvedOrigin>,
}

impl OriginResolver {
    /// Creates a new `OriginResolver`.
    pub fn new(ed_resolver: ExternalDataStoreResolver) -> Self {
        Self {
            ed_resolver,
            origin_cache: CacheBuilder::from_identifier("origin_cache")
                .expect("identifier cannot be invalid")
                .with_capacity(DEFAULT_ORIGIN_CACHE_ITEM_LIMIT)
                .with_time_to_idle(Some(DEFAULT_ORIGIN_CACHE_ITEM_TIME_TO_IDLE))
                .build(),
        }
    }

    fn build_resolved_origin(&self, origin: RawOrigin<'_>) -> ResolvedOrigin {
        let external_data = origin.external_data();
        ResolvedOrigin::from_parts(
            origin.cardinality(),
            origin.process_id().map(EntityId::ContainerPid),
            LocalData::from_raw(origin.local_data()),
            origin.pod_uid().and_then(EntityId::from_pod_uid),
            external_data.and_then(|raw_ed| self.ed_resolver.resolve(raw_ed)),
        )
        .with_external_data_pod_uid(
            external_data
                .map(|raw_ed| raw_ed.pod_uid())
                .filter(|pod_uid| !pod_uid.is_empty())
                .and_then(EntityId::from_pod_uid),
        )
    }

    /// Resolves the External Data of `cached`, an origin from the cache, again, and caches the origin again if the
    /// result changed.
    ///
    /// The container that External Data names can appear after the first lookup. It can also change when the container
    /// restarts. An unchanged result is not cloned.
    fn refresh_external_data(
        &self, origin_key: u64, cached: ResolvedOrigin, raw_ed: &RawExternalData<'_>,
    ) -> ResolvedOrigin {
        let refreshed = self.ed_resolver.with_resolved(raw_ed, |latest| {
            (latest != cached.resolved_external_data())
                .then(|| cached.clone().with_resolved_external_data(latest.cloned()))
        });
        match refreshed {
            Some(refreshed) => {
                self.origin_cache.insert(origin_key, refreshed.clone());
                refreshed
            }
            None => cached,
        }
    }

    /// Returns the resolved origin for the given raw origin.
    ///
    /// If the raw origin is "empty" -- no origin information is available -- then `None` is returned.
    ///
    /// The resolved origin may be cached for speeding up future lookups. Its External Data is resolved again on each
    /// lookup.
    pub fn get_resolved_origin(&self, origin: RawOrigin<'_>) -> Option<ResolvedOrigin> {
        // If there's no origin information at all, then there's nothing to key off of.
        if origin.is_empty() {
            return None;
        }

        // Create the origin key, and populate our cache with the resolved origin if we don't already have it.
        let origin_key = hash_single_fast(&origin);
        match self.origin_cache.get(&origin_key) {
            Some(resolved_origin) => {
                trace!(?origin_key, "Found origin in cache.");
                Some(match origin.external_data() {
                    Some(raw_ed) => self.refresh_external_data(origin_key, resolved_origin, raw_ed),
                    None => resolved_origin,
                })
            }
            None => {
                trace!(?origin_key, "Origin not found in cache. Resolving.");
                let resolved_origin = self.build_resolved_origin(origin);
                self.origin_cache.insert(origin_key, resolved_origin.clone());

                Some(resolved_origin)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    // These tests were restored from a module that was commented out in mid-2025 (commit 6635adbf9f) and never
    // brought back. In the interim, `OriginResolver` was reworked: it no longer performs process-ID -> container-ID
    // alias redirection (that behavior moved to `TagStoreQuerier::get_entity_tags`, whose alias handling is now
    // covered in `stores/tag.rs`), and the old `resolve_origin`/`get_resolved_origin_by_key`/`ResolvedOrigin::container_id`
    // API was replaced by `get_resolved_origin` returning a cached `ResolvedOrigin`. These tests therefore cover the
    // current documented contract of `OriginResolver`: field-to-entity resolution and its caching behavior.
    use std::num::NonZeroUsize;

    use saluki_core::data_model::origin::ExternalData;

    use super::*;
    use crate::workload::{aggregator::MetadataStore as _, stores::ExternalDataStore, MetadataOperation};

    fn origin_resolver() -> OriginResolver {
        let external_data_store = ExternalDataStore::with_entity_limit(NonZeroUsize::new(usize::MAX).unwrap());
        OriginResolver::new(external_data_store.resolver())
    }

    fn raw_origin(
        process_id: Option<u32>, local_data: Option<&'static str>, pod_uid: Option<&'static str>,
    ) -> RawOrigin<'static> {
        let mut origin = RawOrigin::default();
        if let Some(process_id) = process_id {
            origin.set_process_id(process_id);
        }
        origin.set_local_data(local_data);
        origin.set_pod_uid(pod_uid);
        origin
    }

    #[tokio::test]
    async fn get_resolved_origin_returns_none_for_empty_origin() {
        // An origin with no information at all can't be keyed off of, so resolution yields `None`.
        let resolver = origin_resolver();

        assert!(resolver.get_resolved_origin(RawOrigin::default()).is_none());
    }

    #[tokio::test]
    async fn get_resolved_origin_maps_process_id_and_local_data_to_entities() {
        // Resolution derives entity IDs directly from the raw origin's fields: the process ID becomes a `ContainerPid`
        // entity, and the Local Data (here, a bare container ID) becomes a `Container` entity.
        let resolver = origin_resolver();

        let resolved = resolver
            .get_resolved_origin(raw_origin(Some(1234), Some("container-a"), None))
            .expect("non-empty origin should resolve");

        assert_eq!(resolved.process_id(), Some(&EntityId::ContainerPid(1234)));
        assert_eq!(
            resolved.local_data().and_then(LocalData::container),
            Some(&EntityId::Container("container-a".into()))
        );
        assert_eq!(resolved.pod_uid(), None);
    }

    #[test]
    fn local_data_container_prefers_the_container_id() {
        let both = LocalData::from_raw(RawLocalData::parse("ci-abc,in-42")).unwrap();
        assert_eq!(both.container_id(), Some(&EntityId::Container("abc".into())));
        assert_eq!(both.container_inode(), Some(&EntityId::ContainerInode(42)));
        assert_eq!(both.container(), Some(&EntityId::Container("abc".into())));

        let inode = LocalData::from_raw(RawLocalData::parse("in-42")).unwrap();
        assert_eq!(inode.container(), Some(&EntityId::ContainerInode(42)));

        assert_eq!(LocalData::from_raw(RawLocalData::parse("ci-")), None);
    }

    #[tokio::test]
    async fn get_resolved_origin_caches_identical_raw_origins() {
        // Two lookups for equal raw origins must return the very same cached `ResolvedOrigin` instance rather than a
        // freshly rebuilt one -- the documented caching contract.
        let resolver = origin_resolver();

        let origin = raw_origin(Some(1234), Some("container-a"), None);
        let first = resolver.get_resolved_origin(origin.clone()).expect("should resolve");
        let second = resolver.get_resolved_origin(origin).expect("should resolve");

        assert!(
            Arc::ptr_eq(&first.inner, &second.inner),
            "identical raw origins should resolve to the same cached instance"
        );
    }

    #[tokio::test]
    async fn get_resolved_origin_keeps_the_pod_of_unresolved_external_data() {
        // External Data whose container does not resolve still names its pod.
        let resolver = origin_resolver();
        let external_data = |raw: &'static str| {
            let mut origin = RawOrigin::default();
            origin.set_external_data(Some(raw));
            resolver
                .get_resolved_origin(origin)
                .expect("non-empty origin should resolve")
        };

        let unknown_container = external_data("pu-1234,cn-no-such-container,it-false");
        assert!(unknown_container.resolved_external_data().is_none());
        assert_eq!(
            unknown_container.external_data_pod_uid(),
            Some(&EntityId::PodUid("1234".into()))
        );

        // With no pod UID, External Data names no pod.
        assert_eq!(external_data("cn-redis").external_data_pod_uid(), None);
    }

    #[tokio::test]
    async fn get_resolved_origin_resolves_external_data_attached_after_a_miss() {
        // A sender can send External Data before the store has its container, for example while its pod starts. A miss
        // must not stay cached while the sender keeps sending.
        let mut store = ExternalDataStore::with_entity_limit(NonZeroUsize::new(usize::MAX).unwrap());
        let resolver = OriginResolver::new(store.resolver());
        let mut origin = RawOrigin::default();
        origin.set_external_data(Some("pu-1234,cn-redis,it-false"));

        let before = resolver
            .get_resolved_origin(origin.clone())
            .expect("non-empty origin should resolve");
        assert!(before.resolved_external_data().is_none());

        let container = EntityId::Container("abcdef".into());
        store.process_operation(MetadataOperation::attach_external_data(
            container.clone(),
            ExternalData::new("1234".into(), "redis".into()),
        ));

        let after = resolver
            .get_resolved_origin(origin)
            .expect("non-empty origin should resolve");
        assert_eq!(
            after
                .resolved_external_data()
                .map(ResolvedExternalData::container_entity_id),
            Some(&container),
            "the container attached after the first lookup should resolve"
        );
    }

    #[tokio::test]
    async fn get_resolved_origin_follows_a_restarted_container() {
        // A restarted container has a new container ID, and the same pod UID and container name. External Data names the
        // new container once the store has it.
        let mut store = ExternalDataStore::with_entity_limit(NonZeroUsize::new(usize::MAX).unwrap());
        let resolver = OriginResolver::new(store.resolver());
        let mut origin = RawOrigin::default();
        origin.set_external_data(Some("pu-1234,cn-redis,it-false"));
        let external_data = || ExternalData::new("1234".into(), "redis".into());
        let container = |origin: &ResolvedOrigin| {
            origin
                .resolved_external_data()
                .map(|red| red.container_entity_id().clone())
        };

        let first = EntityId::Container("abcdef".into());
        store.process_operation(MetadataOperation::attach_external_data(first.clone(), external_data()));
        let before = resolver.get_resolved_origin(origin.clone()).expect("should resolve");
        assert_eq!(container(&before), Some(first.clone()));

        // While External Data resolves to the same container, the cached instance is returned.
        let again = resolver.get_resolved_origin(origin.clone()).expect("should resolve");
        assert!(Arc::ptr_eq(&before.inner, &again.inner));

        let second = EntityId::Container("bcdefg".into());
        store.process_operation(MetadataOperation::delete(first));
        store.process_operation(MetadataOperation::attach_external_data(second.clone(), external_data()));
        let after = resolver.get_resolved_origin(origin).expect("should resolve");
        assert_eq!(container(&after), Some(second));
    }

    #[tokio::test]
    async fn get_resolved_origin_keeps_the_pod_while_a_container_restarts() {
        // A restarting container is deleted before its replacement exists. External Data then names no container, and
        // still names its pod.
        let mut store = ExternalDataStore::with_entity_limit(NonZeroUsize::new(usize::MAX).unwrap());
        let resolver = OriginResolver::new(store.resolver());
        let mut origin = RawOrigin::default();
        origin.set_external_data(Some("pu-1234,cn-redis,it-false"));
        let pod = EntityId::PodUid("1234".into());

        let container = EntityId::Container("abcdef".into());
        store.process_operation(MetadataOperation::attach_external_data(
            container.clone(),
            ExternalData::new("1234".into(), "redis".into()),
        ));
        let before = resolver.get_resolved_origin(origin.clone()).expect("should resolve");
        assert!(before.resolved_external_data().is_some());
        assert_eq!(before.external_data_pod_uid(), Some(&pod));

        store.process_operation(MetadataOperation::delete(container));
        let during = resolver.get_resolved_origin(origin).expect("should resolve");
        assert!(during.resolved_external_data().is_none());
        assert_eq!(during.external_data_pod_uid(), Some(&pod));
    }

    #[tokio::test]
    async fn get_resolved_origin_distinguishes_different_local_data() {
        // Raw origins that differ only in their Local Data resolve to distinct, non-equal resolved origins.
        let resolver = origin_resolver();

        let resolved_a = resolver
            .get_resolved_origin(raw_origin(Some(1234), Some("container-a"), None))
            .expect("should resolve");
        let resolved_b = resolver
            .get_resolved_origin(raw_origin(Some(1234), Some("container-b"), None))
            .expect("should resolve");

        assert_ne!(resolved_a, resolved_b);
        assert_eq!(
            resolved_a.local_data().and_then(LocalData::container),
            Some(&EntityId::Container("container-a".into()))
        );
        assert_eq!(
            resolved_b.local_data().and_then(LocalData::container),
            Some(&EntityId::Container("container-b".into()))
        );
    }
}
