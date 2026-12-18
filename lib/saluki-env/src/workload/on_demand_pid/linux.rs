use std::{num::NonZeroUsize, time::Duration};

use saluki_common::sync::shutdown::ShutdownHandle;
use saluki_core::cache::{Cache, CacheBuilder};
use saluki_core::runtime::{self, ScopeGuard};
use saluki_error::GenericError;
use saluki_metrics::{static_metrics, Gauge};
use stringtheory::interning::{GenericMapInterner, Interner as _};
use tokio::{pin, select, time::sleep};
use tracing::{debug, trace};

use crate::workload::helpers::cgroups::{
    get_self_cgroup_controller_inode, get_self_container_id, CgroupsConfiguration, CgroupsReader,
};
use crate::workload::EntityId;

#[static_metrics(prefix = pid_resolver)]
#[derive(Clone)]
struct Telemetry {
    interner_capacity_bytes: Gauge,
    interner_len_bytes: Gauge,
    interner_entries: Gauge,
}

type PIDCache = Cache<u32, Option<EntityId>>;
const DEFAULT_PID_CACHE_CACHED_PIDS_LIMIT: usize = 500_000;
const DEFAULT_PID_CACHE_IDLE_PID_EXPIRATION: Duration = Duration::from_secs(30);

pub struct ResolverImpl {
    cgroups_reader: CgroupsReader,
    interner: GenericMapInterner,
    pid_mappings_cache: PIDCache,

    /// The background tasks of the resolver and of its cache.
    ///
    /// The tasks stop when the resolver is dropped. They stop earlier if the process that owns them stops first.
    _drivers: ScopeGuard,
}

impl ResolverImpl {
    /// Creates a `ResolverImpl` from the given cgroups configuration, and spawns its background tasks.
    ///
    /// # Errors
    ///
    /// If a cgroups hierarchy can't be found, or the internal cache can't be created, an error is returned.
    pub fn spawn(cgroups_config: &CgroupsConfiguration, interner: GenericMapInterner) -> Result<Self, GenericError> {
        let telemetry = Telemetry::new();
        telemetry
            .interner_capacity_bytes()
            .set(interner.capacity_bytes() as f64);

        let cgroups_reader = match CgroupsReader::try_from_config(cgroups_config, interner.clone())? {
            Some(reader) => reader,
            None => {
                return Err(GenericError::msg("Failed to detect any cgroups v1/v2 hierarchy."));
            }
        };

        let cache_builder = CacheBuilder::from_identifier("on_demand_pid_resolver")?
            .with_capacity(NonZeroUsize::new(DEFAULT_PID_CACHE_CACHED_PIDS_LIMIT).unwrap())
            .with_time_to_idle(Some(DEFAULT_PID_CACHE_IDLE_PID_EXPIRATION));

        // The background tasks of this resolver run in a scope that the resolver owns, and its cache starts its own tasks
        // inside that scope. Thus, all of these tasks appear below the resolver, and they stop when the resolver is
        // dropped. If the resolver is built outside supervision, its tasks run detached.
        let mut drivers = runtime::scope::nested_or_detached("pid_resolver");
        let pid_mappings_cache = drivers.enter_sync(|| cache_builder.build());

        // Report the usage of the interner while the resolver exists.
        let (telemetry_interner, telemetry) = (interner.clone(), telemetry.clone());
        drivers.spawn(
            runtime::worker_with_shutdown("telemetry", move |shutdown| {
                drive_telemetry(telemetry_interner, telemetry, shutdown)
            })
            .build(),
        );

        Ok(Self {
            cgroups_reader,
            interner,
            pid_mappings_cache,
            _drivers: drivers,
        })
    }

    /// Resolves a process ID to the container ID of the container is part of.
    ///
    /// If the process ID isn't part of a container, or can't be found, `None` is returned.
    pub fn resolve(&self, process_id: u32) -> Option<EntityId> {
        // First, check our PID mapping cache.
        if let Some(container_id) = self.pid_mappings_cache.get(&process_id) {
            match &container_id {
                Some(container_id) => {
                    trace!(
                        "Resolved PID {} to container ID {} from cache.",
                        process_id,
                        container_id
                    );
                }
                None => trace!("Found cached negative container ID lookup for PID {}.", process_id),
            }
            return container_id;
        }

        // If we don't have a mapping, query the host OS for it.
        match self.cgroups_reader.get_cgroup_by_pid(process_id) {
            Some(cgroup) => {
                let container_eid = EntityId::Container(cgroup.into_container_id());

                debug!("Resolved PID {} to container ID {}.", process_id, container_eid);

                self.pid_mappings_cache.insert(process_id, Some(container_eid.clone()));
                Some(container_eid)
            }
            None => {
                debug!(
                    "Failed to resolve container ID for PID {}. Process ID may not be part of a container.",
                    process_id
                );
                self.pid_mappings_cache.insert(process_id, None);
                None
            }
        }
    }

    /// Resolves the current process's container entity from local cgroup membership.
    ///
    /// The entity is whichever form we could establish: a container ID when our cgroup path names one, otherwise the
    /// inode of our cgroup controller, which the cgroups metadata collector aliases to the container ID while walking
    /// the host's hierarchy. Callers that resolve tags get the same answer either way; callers that need the container
    /// ID itself have to resolve the alias.
    ///
    /// The inode form is only available under the cgroups v2 unified hierarchy.
    pub fn resolve_self_container(&self) -> Option<EntityId> {
        // Try the cgroup path first. It's self-verifying -- either it names a container or it doesn't -- whereas the
        // inode below is only useful if the collector has aliased it, which we can't check from here.
        if let Some(container_id) = get_self_container_id(&self.interner) {
            return Some(EntityId::Container(container_id));
        }

        // In our own cgroup namespace, `/proc/self/cgroup` reads `0::/` and names nothing, but the namespace root is
        // our own cgroup, whose inode is the one the collector saw walking the host's hierarchy.
        //
        // That alias map is keyed on a bare inode, so it only holds if both inodes come from the same filesystem --
        // and these are different mounts whenever the collector reads a host-mapped cgroupfs. So each end is checked
        // separately: `get_self_cgroup_controller_inode` returns `None` unless ours is cgroup2, and `is_unified`
        // covers the collector's. Hybrid hosts are why the latter is load-bearing: `try_from_config` prefers v1
        // whenever any v1 controller is mounted, so the map can be keyed on memory-controller inodes while our own
        // mount is the unified one. (Two cgroup2 mounts still aren't provably the same one, which would need
        // `(dev, ino)` keys.)
        if self.cgroups_reader.is_unified() {
            if let Some(controller_inode) = get_self_cgroup_controller_inode() {
                return Some(EntityId::ContainerInode(controller_inode));
            }
        }

        debug!("Could not resolve own container: cgroup path named no container, and no usable controller inode.");

        None
    }
}

async fn drive_telemetry(interner: GenericMapInterner, telemetry: Telemetry, shutdown: ShutdownHandle) {
    pin!(shutdown);

    loop {
        select! {
            _ = &mut shutdown => break,
            _ = sleep(Duration::from_secs(1)) => {}
        }

        telemetry.interner_entries().set(interner.len() as f64);
        telemetry
            .interner_capacity_bytes()
            .set(interner.capacity_bytes() as f64);
        telemetry.interner_len_bytes().set(interner.len_bytes() as f64);
    }
}
