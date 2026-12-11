//! A workload provider based on the Datadog Agent's remote tagger and workloadmeta APIs.

use std::{future::Future, num::NonZeroUsize, time::Duration};

use datadog_agent_commons::ipc::config::RemoteAgentClientConfiguration;
use futures::{stream, Stream, StreamExt as _};
use saluki_core::{
    accounting::{ComponentRegistry, MemoryBounds, MemoryBoundsBuilder},
    data_model::{
        origin::{OriginTagCardinality, RawOrigin},
        tags::SharedTagSet,
    },
    health::{Health, HealthRegistry},
    runtime::{RestartStrategy, Supervisor},
    support::SubsystemIdentifier,
};
#[cfg(unix)]
use saluki_env::features::Feature;
#[cfg(target_os = "linux")]
use saluki_env::workload::{collectors::CgroupsMetadataCollector, CgroupsConfiguration};
#[cfg(unix)]
use saluki_env::workload::{collectors::ContainerdMetadataCollector, ContainerdConfiguration};
use saluki_env::{
    features::FeatureDetector,
    workload::{
        aggregator::MetadataAggregator,
        collectors::MetadataCollectorWorker,
        entity::EntityId,
        origin::{OriginResolver, ResolvedOrigin},
        stores::{ExternalDataStore, ExternalDataStoreResolver, TagStore, TagStoreQuerier},
        OnDemandPIDResolver,
    },
    WorkloadProvider,
};
use saluki_error::{generic_error, GenericError};
use saluki_io::net::util::{retry::ExponentialBackoff, tonic::StatusError};
use saluki_metrics::Counter;
use stringtheory::{interning::GenericMapInterner, MetaString};
use tokio::time::sleep;
use tonic::{Code, Status};
use tracing::{debug, warn};

mod api;
use self::api::RemoteAgentWorkloadAPIWorker;
use crate::env::{root_provider_id, WorkloadSettings};

mod collectors;
use self::collectors::{RemoteAgentTaggerMetadataCollector, RemoteAgentWorkloadMetadataCollector};

// TODO: Make these configurable.

// SAFETY: The value is demonstrably not zero.
const DEFAULT_TAG_STORE_ENTITY_LIMIT: NonZeroUsize = NonZeroUsize::new(2000).unwrap();

// SAFETY: The value is demonstrably not zero.
const DEFAULT_EXTERNAL_DATA_STORE_ENTITY_LIMIT: NonZeroUsize = NonZeroUsize::new(2000).unwrap();

/// Datadog Agent-based workload provider.
///
/// This provider is based primarily on the remote tagger API exposed by the Datadog Agent, which handles the bulk of
/// the work by collecting and aggregating tags for container entities. This remote tagger API operates in a streaming
/// fashion, which the provider uses to stream update operations to the tag store.
///
/// Additionally, two collectors are optionally used: a `containerd` collector and a `cgroups` collector. The
/// `containerd` collector will, if containerd is running, be used to collect metadata that allows mapping container
/// PIDs (UDS-based Origin Detection) to container IDs. The `cgroups` collector will collect metadata about the current
/// set of cgroups v1/v2 controllers, tracking any controllers which appear related to containers and storing a mapping
/// of controller inodes to container IDs.
///
/// These additional collectors are necessary to bridge the gap from container PID and cgroup controller inode, as the
/// remote tagger API doesn't stream us these mappings itself and only deals with resolved container IDs.
#[derive(Clone)]
pub struct RemoteAgentWorkloadProvider {
    tags_querier: TagStoreQuerier,
    eds_resolver: ExternalDataStoreResolver,
    origin_resolver: OriginResolver,
    on_demand_pid_resolver: OnDemandPIDResolver,
}

impl RemoteAgentWorkloadProvider {
    /// Creates a provider and the [`Supervisor`] that drives its collectors.
    ///
    /// # Errors
    ///
    /// If there is an issue creating the underlying metadata collectors, an error is returned.
    pub async fn new(
        settings: &WorkloadSettings, client_config: &RemoteAgentClientConfiguration,
        component_registry: &ComponentRegistry, health_registry: &HealthRegistry,
    ) -> Result<(Self, Supervisor), GenericError> {
        let string_interner_size_bytes = settings.string_interner_size_bytes;
        let workload_provider_id = root_provider_id().child("workload").child("remote_agent");
        let mut provider_bounds = component_registry.bounds_builder(&workload_provider_id);

        let string_interner = GenericMapInterner::new(string_interner_size_bytes);

        provider_bounds
            .subcomponent("string_interner")
            .firm()
            .with_fixed_amount("string interner", string_interner_size_bytes.get());

        // Construct our metadata aggregator and any relevant metadata collectors based on the detected features we've
        // been given.
        let aggregator_id = workload_provider_id.clone().child("aggregator");
        let aggregator_health = health_registry
            .register_component(&aggregator_id)
            .ok_or_else(|| generic_error!("Component '{aggregator_id}' already registered in health registry."))?;
        let (mut aggregator, operations_tx) = MetadataAggregator::new(aggregator_health);

        let collectors_root = workload_provider_id.child("collectors");
        let mut collector_bounds = provider_bounds.subcomponent("collectors");
        let mut collector_workers: Vec<MetadataCollectorWorker> = Vec::new();

        let containerd_socket_path = settings.containerd_socket_path.clone();
        let container_proc_root = settings.proc_root.clone();
        let container_cgroup_root = settings.cgroup_root.clone();

        let feature_detector = FeatureDetector::automatic(containerd_socket_path.clone());

        // Add the containerd collector if the feature is available.
        #[cfg(unix)]
        if feature_detector.is_feature_available(Feature::Containerd) {
            let containerd_config = ContainerdConfiguration {
                connection_timeout: settings.containerd_connection_timeout,
                query_timeout: settings.containerd_query_timeout,
            };
            let cri_collector = build_collector(
                &collectors_root,
                "containerd",
                health_registry,
                &mut collector_bounds,
                |health| {
                    ContainerdMetadataCollector::new(
                        containerd_socket_path.clone(),
                        &containerd_config,
                        health,
                        string_interner.clone(),
                    )
                },
            )
            .await?;

            collector_workers.push(MetadataCollectorWorker::new(cri_collector, operations_tx.clone()));
        }

        // Add the cgroups collector if the feature if we're on Linux.
        #[cfg(target_os = "linux")]
        {
            let cgroups_config = CgroupsConfiguration::new(
                container_proc_root.clone(),
                container_cgroup_root.clone(),
                &feature_detector,
            );
            let cgroups_collector = build_collector(
                &collectors_root,
                "cgroups",
                health_registry,
                &mut collector_bounds,
                |health| CgroupsMetadataCollector::new(&cgroups_config, health, string_interner.clone()),
            )
            .await?;

            collector_workers.push(MetadataCollectorWorker::new(cgroups_collector, operations_tx.clone()));
        }

        // Finally, add the Remote Agent collectors: one for the tagger, and one for workloadmeta.
        let ra_tags_collector = build_collector(
            &collectors_root,
            "remote_agent_tags",
            health_registry,
            &mut collector_bounds,
            |health| RemoteAgentTaggerMetadataCollector::new(client_config, health, string_interner.clone()),
        )
        .await?;

        collector_workers.push(MetadataCollectorWorker::new(ra_tags_collector, operations_tx.clone()));

        let ra_wmeta_collector = build_collector(
            &collectors_root,
            "remote_agent_wmeta",
            health_registry,
            &mut collector_bounds,
            |health| RemoteAgentWorkloadMetadataCollector::new(client_config, health, string_interner.clone()),
        )
        .await?;

        collector_workers.push(MetadataCollectorWorker::new(ra_wmeta_collector, operations_tx));

        // Create and attach the various metadata stores.
        let tag_store = TagStore::with_entity_limit(DEFAULT_TAG_STORE_ENTITY_LIMIT);
        let tags_querier = tag_store.querier();

        aggregator.add_store(tag_store);

        let external_data_store = ExternalDataStore::with_entity_limit(DEFAULT_EXTERNAL_DATA_STORE_ENTITY_LIMIT);
        let eds_resolver = external_data_store.resolver();

        aggregator.add_store(external_data_store);

        let on_demand_pid_resolver = OnDemandPIDResolver::new(
            container_proc_root,
            container_cgroup_root,
            &feature_detector,
            string_interner,
        )?;
        let origin_resolver = OriginResolver::new(eds_resolver.clone());

        // With the aggregator configured, update the memory bounds before handing it off to the supervisor.
        provider_bounds.with_subcomponent("aggregator", &aggregator);

        let api_worker = RemoteAgentWorkloadAPIWorker::from_state(tags_querier.clone(), eds_resolver.clone());

        // Build the workload supervisor.
        let mut supervisor = Supervisor::new("workload")?
            .with_restart_strategy(RestartStrategy::one_to_one().with_intensity_and_period(5, Duration::from_secs(30)));
        supervisor.add_worker(aggregator);
        for worker in collector_workers {
            supervisor.add_worker(worker);
        }
        supervisor.add_worker(api_worker);

        let provider = Self {
            tags_querier,
            eds_resolver,
            origin_resolver,
            on_demand_pid_resolver,
        };

        Ok((provider, supervisor))
    }
}

impl WorkloadProvider for RemoteAgentWorkloadProvider {
    fn get_tags_for_entity(&self, entity_id: &EntityId, cardinality: OriginTagCardinality) -> Option<SharedTagSet> {
        // Query the tag store for the tags associated with the given entity ID.
        match self.tags_querier.get_entity_tags(entity_id, cardinality) {
            Some(tags) => Some(tags),
            None => {
                // If no tags came back, check if the entity ID is a PID. If it is, we can try to resolve it to a
                // container ID first before trying again.
                if let EntityId::ContainerPid(pid) = entity_id {
                    if let Some(container_id) = self.on_demand_pid_resolver.resolve(*pid) {
                        // If we successfully resolved the PID to a container ID, try again.
                        return self.tags_querier.get_entity_tags(&container_id, cardinality);
                    }
                }

                None
            }
        }
    }

    fn get_self_container_tags(&self) -> Option<SharedTagSet> {
        let self_container_entity = self.on_demand_pid_resolver.resolve_self_container()?;
        self.tags_querier
            .get_entity_tags(&self_container_entity, OriginTagCardinality::Low)
    }

    fn get_resolved_origin(&self, origin: RawOrigin<'_>) -> Option<ResolvedOrigin> {
        self.origin_resolver.get_resolved_origin(origin)
    }

    fn get_container_id_for_origin(&self, origin: &RawOrigin<'_>) -> Option<MetaString> {
        container_id_for_origin(
            &self.tags_querier,
            &self.eds_resolver,
            |process_id| self.on_demand_pid_resolver.resolve(process_id),
            origin,
        )
    }
}

/// Gets the container ID of an origin.
///
/// The order matches `GenerateContainerIDFromOriginInfo` in the Datadog Agent tagger: the Local Data container ID, the
/// process ID, the Local Data cgroup inode, and then External Data. An empty container ID counts as not found.
/// <https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/comp/core/tagger/impl/tagger.go#L296-L354>
///
/// A process ID resolves through `resolve_pid` (procfs) first, then through the containerd alias. The containerd
/// fallback is specific to ADP. When the Agent can read the host procfs, its procfs lookup replaces its containerd
/// lookup, so it never tries containerd after procfs. When it can't, the Agent uses containerd alone. The fallback lets
/// ADP cover both cases without a choice at startup.
/// <https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/pkg/util/containers/metrics/system/collector_linux.go#L120-L185>
///
/// A cgroup inode resolves through the cgroups alias.
fn container_id_for_origin(
    tags_querier: &TagStoreQuerier, eds_resolver: &ExternalDataStoreResolver,
    resolve_pid: impl FnOnce(u32) -> Option<EntityId>, origin: &RawOrigin<'_>,
) -> Option<MetaString> {
    fn container_id(entity_id: Option<EntityId>) -> Option<MetaString> {
        entity_id?
            .try_into_container()
            .filter(|container_id| !container_id.is_empty())
    }

    let local_data = origin.local_data();
    if let Some(container_id) = local_data.container_id() {
        return Some(container_id.into());
    }

    if let Some(process_id) = origin.process_id() {
        let found = container_id(resolve_pid(process_id))
            .or_else(|| container_id(tags_querier.get_alias_target(&EntityId::ContainerPid(process_id))));
        if found.is_some() {
            return found;
        }
    }

    if let Some(inode) = local_data.inode() {
        if let Some(found) = container_id(tags_querier.get_alias_target(&EntityId::ContainerInode(inode))) {
            return Some(found);
        }
    }

    let resolved_external_data = eds_resolver.resolve(origin.external_data()?)?;
    container_id(Some(resolved_external_data.container_entity_id().clone()))
}

// Keep Core Agent disconnects out of the supervisor's shared restart budget. Poll this stream alongside
// the collector's liveness responder so it can answer probes even while a reconnect timer is pending.
fn reconnecting_stream<'a, T, S, F>(
    collector_name: &'static str, rpc_errors: &'a Counter, mut open: F,
) -> impl Stream<Item = Result<T, StatusError>> + use<'a, T, S, F>
where
    S: Stream<Item = Result<T, Status>> + Unpin,
    F: FnMut() -> S,
{
    let stream = open();
    let backoff = ExponentialBackoff::new(Duration::from_secs(1), Duration::from_secs(30));
    stream::try_unfold(
        (open, stream, backoff),
        move |(mut open, mut stream, mut backoff)| async move {
            // Each delivered response resets the delay for the next disconnect.
            let mut disconnects = 0u32;
            loop {
                let error = match stream.next().await {
                    Some(Ok(response)) => {
                        if disconnects > 0 {
                            debug!(collector_name, "Reconnected Core Agent stream.");
                        }
                        return Ok(Some((response, (open, stream, backoff))));
                    }
                    Some(Err(status)) => {
                        rpc_errors.increment(1);
                        let code = status.code();
                        let error = StatusError::from(status);
                        if code != Code::Unavailable {
                            return Err(error);
                        }
                        Some(error)
                    }
                    None => None,
                };

                drop(stream);
                let delay = backoff.get_backoff_duration(disconnects);
                disconnects = disconnects.saturating_add(1);
                if let Some(error) = error {
                    warn!(collector_name, %error, ?delay, "Core Agent stream unavailable. Retrying.");
                } else {
                    debug!(collector_name, ?delay, "Core Agent stream ended. Reconnecting.");
                }
                sleep(delay).await;
                stream = open();
            }
        },
    )
}

async fn build_collector<F, Fut, O>(
    collectors_root: &SubsystemIdentifier, collector_name: &str, health_registry: &HealthRegistry,
    bounds_builder: &mut MemoryBoundsBuilder<'_>, build: F,
) -> Result<O, GenericError>
where
    F: FnOnce(Health) -> Fut,
    Fut: Future<Output = Result<O, GenericError>>,
    O: MemoryBounds,
{
    let collector_id = collectors_root.clone().child(collector_name);
    let health = health_registry
        .register_component(&collector_id)
        .ok_or_else(|| generic_error!("Component '{collector_id}' already registered in health registry."))?;
    let collector = build(health).await?;
    bounds_builder.with_subcomponent(collector_name, &collector);

    Ok(collector)
}

#[cfg(test)]
mod tests {
    use std::{
        future::poll_fn,
        sync::{atomic::Ordering::Relaxed, Arc},
        task::Poll,
    };

    use saluki_core::data_model::origin::ExternalData;
    use saluki_env::workload::{aggregator::MetadataStore as _, MetadataOperation};
    use saluki_metrics::reexport::metrics::atomics::AtomicU64;
    use tokio::{
        pin,
        time::{advance, timeout, Instant},
    };

    use super::*;

    const ENTITY_LIMIT: NonZeroUsize = NonZeroUsize::new(16).unwrap();

    async fn poll_once<F: Future>(future: F) -> Poll<F::Output> {
        pin!(future);
        poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
    }

    #[tokio::test(start_paused = true)]
    async fn core_agent_stream_retries_without_exiting_the_collector() {
        // Repeated connection refusals must not escape the watch loop and exhaust the workload supervisor.
        let errors = Arc::new(AtomicU64::new(0));
        let rpc_errors = Counter::from_arc(Arc::clone(&errors));
        let start = Instant::now();
        let mut opens = Vec::new();
        {
            let updates = reconnecting_stream("test_collector", &rpc_errors, || {
                opens.push(start.elapsed().as_millis());
                let item = if opens.len() <= 7 {
                    Err(Status::unavailable("tcp connect error"))
                } else {
                    Ok(opens.len())
                };
                stream::iter([item])
            });
            pin!(updates);

            // A liveness probe can cancel a pending `next` without discarding the reconnect timer.
            assert!(poll_once(updates.next()).await.is_pending());
            advance(Duration::from_millis(500)).await;
            assert_eq!(updates.next().await.unwrap().unwrap(), 8);
            assert_eq!(errors.load(Relaxed), 7);

            // The recovered stream closes cleanly; reconnect at the initial delay without counting an RPC error.
            assert!(poll_once(updates.next()).await.is_pending());
            assert_eq!(updates.next().await.unwrap().unwrap(), 9);
            assert_eq!(errors.load(Relaxed), 7);

            // Dropping the stream during backoff cancels further subscriptions, as on worker shutdown.
            assert!(poll_once(updates.next()).await.is_pending());
        }
        advance(Duration::from_secs(30)).await;
        assert_eq!(opens, [0, 1_000, 3_000, 7_000, 15_000, 31_000, 61_000, 91_000, 92_000]);
    }

    #[tokio::test(start_paused = true)]
    async fn core_agent_stream_propagates_non_retryable_status() {
        let rpc_errors = Counter::noop();
        let updates = reconnecting_stream("test_collector", &rpc_errors, || {
            stream::iter([Err::<(), _>(Status::permission_denied("denied"))])
        });
        pin!(updates);

        let response = timeout(Duration::from_secs(1), updates.next()).await.unwrap().unwrap();
        assert_eq!(response.unwrap_err().to_string(), "PermissionDenied(denied)");
        assert!(updates.next().await.is_none());
    }

    fn container(id: &'static str) -> EntityId {
        EntityId::Container(MetaString::from_static(id))
    }

    /// Stores with a containerd alias for PID 10, a cgroups alias for inode 42, and External Data for a pod container.
    fn stores() -> (TagStoreQuerier, ExternalDataStoreResolver) {
        let mut tag_store = TagStore::with_entity_limit(ENTITY_LIMIT);
        tag_store.process_operation(MetadataOperation::add_alias(
            EntityId::ContainerPid(10),
            container("containerd"),
        ));
        tag_store.process_operation(MetadataOperation::add_alias(
            EntityId::ContainerInode(42),
            container("cgroups"),
        ));

        let mut external_data_store = ExternalDataStore::with_entity_limit(ENTITY_LIMIT);
        external_data_store.process_operation(MetadataOperation::attach_external_data(
            container("external"),
            ExternalData::new("pod".into(), "app".into()),
        ));

        (tag_store.querier(), external_data_store.resolver())
    }

    /// Resolves `origin`, with procfs resolving PID 7 and PID 10 to `procfs`.
    fn resolve(origin: &RawOrigin<'_>) -> Option<MetaString> {
        let (tags_querier, eds_resolver) = stores();
        let procfs = |process_id| matches!(process_id, 7 | 10).then(|| container("procfs"));
        container_id_for_origin(&tags_querier, &eds_resolver, procfs, origin)
    }

    fn origin(
        local_data: Option<&'static str>, process_id: Option<u32>, external_data: Option<&'static str>,
    ) -> RawOrigin<'static> {
        let mut origin = RawOrigin::default();
        origin.set_local_data(local_data);
        if let Some(process_id) = process_id {
            origin.set_process_id(process_id);
        }
        origin.set_external_data(external_data);
        origin
    }

    #[test]
    fn local_data_container_id_wins() {
        let found = resolve(&origin(Some("ci-local,in-42"), Some(7), Some("cn-app,pu-pod")));
        assert_eq!(found.as_deref(), Some("local"));
    }

    #[test]
    fn empty_local_data_container_id_falls_through() {
        assert_eq!(resolve(&origin(Some("ci-"), Some(7), None)).as_deref(), Some("procfs"));
    }

    #[test]
    fn process_id_resolves_through_procfs_then_the_alias() {
        assert_eq!(resolve(&origin(None, Some(10), None)).as_deref(), Some("procfs"));

        let (tags_querier, eds_resolver) = stores();
        let found = container_id_for_origin(&tags_querier, &eds_resolver, |_| None, &origin(None, Some(10), None));
        assert_eq!(found.as_deref(), Some("containerd"));
    }

    #[test]
    fn process_id_wins_over_inode_and_external_data() {
        let found = resolve(&origin(Some("in-42"), Some(7), Some("cn-app,pu-pod")));
        assert_eq!(found.as_deref(), Some("procfs"));
    }

    #[test]
    fn unresolved_process_id_falls_through_to_inode() {
        let found = resolve(&origin(Some("in-42"), Some(8), Some("cn-app,pu-pod")));
        assert_eq!(found.as_deref(), Some("cgroups"));
    }

    #[test]
    fn inode_resolves_even_when_its_container_has_no_tags() {
        assert_eq!(resolve(&origin(Some("in-42"), None, None)).as_deref(), Some("cgroups"));
    }

    #[test]
    fn unknown_inode_falls_through_to_external_data() {
        let found = resolve(&origin(Some("in-43"), None, Some("cn-app,pu-pod")));
        assert_eq!(found.as_deref(), Some("external"));
    }

    #[test]
    fn nothing_resolves() {
        assert_eq!(resolve(&RawOrigin::default()), None);
        assert_eq!(resolve(&origin(Some("in-43"), Some(8), Some("cn-other,pu-pod"))), None);

        let mut pod_only = RawOrigin::default();
        pod_only.set_pod_uid("pod");
        assert_eq!(resolve(&pod_only), None);
    }
}
