use std::{path::PathBuf, time::Duration};

use async_stream::stream;
use async_trait::async_trait;
use containerd_protos::{services::namespaces::v1::Namespace, v1::types::Process};
use futures::{stream::select_all, Stream, StreamExt as _};
use saluki_core::accounting::{MemoryBounds, MemoryBoundsBuilder};
use saluki_core::health::Health;
use saluki_error::GenericError;
use saluki_metrics::{static_metrics, Counter};
use stringtheory::interning::{GenericMapInterner, Interner as _};
use tokio::{
    select,
    sync::mpsc,
    time::{sleep, Instant},
};
use tracing::{debug, error, warn};

use super::MetadataCollector;
use crate::workload::{
    entity::EntityId,
    helpers::containerd::{
        events::{ContainerdEvent, ContainerdTopic},
        ClientError, ContainerdClient, ContainerdConfiguration,
    },
    metadata::MetadataOperation,
};

static CONTAINERD_WATCH_EVENTS: &[ContainerdTopic] = &[ContainerdTopic::TaskStarted, ContainerdTopic::TaskDeleted];
const MIN_EVENT_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_EVENT_RECONNECT_DELAY: Duration = Duration::from_secs(30);

#[static_metrics(prefix = containerd_metadata_collector, labels(namespace))]
#[derive(Clone)]
struct Telemetry {
    rpc_errors_total: Counter,
    intern_failed_total: Counter,
    events_task_started_total: Counter,
    events_task_deleted_total: Counter,
}

/// A metadata collector that watches for updates from containerd.
pub struct ContainerdMetadataCollector {
    client: ContainerdClient,
    watched_namespaces: Vec<Namespace>,
    tag_interner: GenericMapInterner,
    health: Health,
}

impl ContainerdMetadataCollector {
    /// Creates a new `ContainerdMetadataCollector` from the given containerd configuration.
    ///
    /// If `socket_path` is given, that path is used. Otherwise, well-known paths are probed.
    ///
    /// # Errors
    ///
    /// If the containerd gRPC client can't be created, or listing the namespaces in the containerd runtime fails, an
    /// error will be returned.
    pub async fn new(
        socket_path: Option<PathBuf>, containerd_config: &ContainerdConfiguration, health: Health,
        tag_interner: GenericMapInterner,
    ) -> Result<Self, GenericError> {
        let client = ContainerdClient::new(socket_path, containerd_config).await?;
        let watched_namespaces = client.list_namespaces().await?;

        Ok(Self {
            client,
            watched_namespaces,
            tag_interner,
            health,
        })
    }
}

#[async_trait]
impl MetadataCollector for ContainerdMetadataCollector {
    fn name(&self) -> &'static str {
        "containerd"
    }

    async fn watch(&mut self, operations_tx: &mut mpsc::Sender<MetadataOperation>) -> Result<(), GenericError> {
        self.health.mark_ready();

        // Create a watcher for each namespace, and then join all of their watch streams, which then we'll just funnel
        // back to the operations channel.
        let watchers = self
            .watched_namespaces
            .iter()
            .map(|ns| NamespaceWatcher::new(self.client.clone(), ns.clone(), self.tag_interner.clone()).watch());

        let mut operations_stream = select_all(watchers);

        loop {
            select! {
                _ = self.health.live() => {},
                maybe_operation = operations_stream.next() => match maybe_operation {
                    Some(operation) => {
                        operations_tx.send(operation).await?;
                    },
                    None => break,
                },
            }
        }

        self.health.mark_not_ready();

        Ok(())
    }
}

impl MemoryBounds for ContainerdMetadataCollector {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        // TODO: Kind of a throwaway calculation because nothing about the gRPC client can really be bounded at the
        // moment, and we also don't have any way to know the number of namespaces we'll be monitoring a priori.
        builder
            .firm()
            .with_fixed_amount("self struct", std::mem::size_of::<Self>());
    }
}

struct NamespaceWatcher {
    namespace: Namespace,
    client: ContainerdClient,
    tag_interner: GenericMapInterner,
    telemetry: Telemetry,
}

impl NamespaceWatcher {
    fn new(client: ContainerdClient, namespace: Namespace, tag_interner: GenericMapInterner) -> Self {
        let telemetry = Telemetry::new(&namespace.name);
        Self {
            client,
            namespace,
            tag_interner,
            telemetry,
        }
    }

    async fn process_event(&self, event: ContainerdEvent) -> Option<MetadataOperation> {
        match event {
            ContainerdEvent::TaskStarted { id, pid } => {
                self.telemetry.events_task_started_total().increment(1);
                let pid_entity_id = EntityId::ContainerPid(pid);
                let container_entity_id = EntityId::Container(id);
                Some(MetadataOperation::add_alias(pid_entity_id, container_entity_id))
            }
            ContainerdEvent::TaskDeleted { pid, .. } => {
                self.telemetry.events_task_deleted_total().increment(1);
                Some(MetadataOperation::delete(EntityId::ContainerPid(pid)))
            }
        }
    }

    async fn build_initial_metadata_operations(&self) -> Option<Vec<MetadataOperation>> {
        let tasks = match self.client.list_tasks(&self.namespace).await {
            Ok(tasks) => tasks,
            Err(e) => {
                self.telemetry.rpc_errors_total().increment(1);
                error!(namespace = self.namespace.name, error = %e, "Error listing tasks.");
                return None;
            }
        };

        Some(task_alias_operations(
            tasks,
            &self.namespace.name,
            &self.tag_interner,
            &self.telemetry,
        ))
    }

    fn watch(self) -> impl Stream<Item = MetadataOperation> + Unpin {
        debug!(
            namespace = self.namespace.name,
            "Starting containerd namespace watcher."
        );

        // We watch the given namespace for all of the relevant events, and convert those into metadata operations that
        // we pass back to be collected by the parent watcher task, which then forwards them to the metadata aggregator.
        Box::pin(stream! {
            // Scan the existing tasks of the namespace first, to prime the store.
            if let Some(initial_operations) = self.build_initial_metadata_operations().await {
                for operation in initial_operations {
                    yield operation;
                }
            }

            // Now watch for events.
            let mut retry_delay = MIN_EVENT_RECONNECT_DELAY;
            loop {
                // TODO: We should be creating this stream -- and polling it! -- before we build our initial metadata
                // operations in order to ensure that we have an overlap between new events and the initial scan.
                let rpc_error = match self.client.watch_events(CONTAINERD_WATCH_EVENTS, &self.namespace).await {
                    Ok(mut event_stream) => {
                        let connected_at = Instant::now();
                        let err = loop {
                            match event_stream.next().await {
                                Some(Ok(event)) => {
                                    retry_delay = MIN_EVENT_RECONNECT_DELAY;
                                    if let Some(operation) = self.process_event(event).await {
                                        yield operation;
                                    }
                                }
                                Some(Err(e @ ClientError::InvalidEvent { .. })) => {
                                    warn!(namespace = self.namespace.name, error = %e, "Ignoring an invalid container event.");
                                }
                                Some(Err(e @ ClientError::Response { .. })) => break Some(e),
                                None => break None,
                            }
                        };
                        if connected_at.elapsed() >= MAX_EVENT_RECONNECT_DELAY {
                            retry_delay = MIN_EVENT_RECONNECT_DELAY;
                        }
                        err
                    }
                    Err(e) => Some(e),
                };
                if let Some(e) = rpc_error {
                    self.telemetry.rpc_errors_total().increment(1);
                    error!(
                        namespace = self.namespace.name,
                        error = %e,
                        retry_in_secs = retry_delay.as_secs(),
                        "Error watching container events."
                    );
                } else {
                    warn!(
                        namespace = self.namespace.name,
                        retry_in_secs = retry_delay.as_secs(),
                        "Container event stream ended unexpectedly."
                    );
                }

                sleep(retry_delay).await;
                retry_delay = (retry_delay * 2).min(MAX_EVENT_RECONNECT_DELAY);
            }
        })
    }
}

/// Builds an alias from the main PID of each task to its container.
///
/// Only main PIDs get an alias, because `TaskDeleted` names the main PID and so removes every alias made here. A
/// stopped task keeps its alias until `TaskDeleted`, the same as a task that starts after the scan. The Datadog Agent's
/// containerd collector also takes only the main PID of each task, whatever its status:
/// <https://github.com/DataDog/datadog-agent/blob/92824ec3d3f4a4c5b0926452999a39df5b4eb850/comp/core/workloadmeta/collectors/internal/containerd/container_builder.go#L62-L70>
fn task_alias_operations(
    tasks: Vec<Process>, namespace: &str, tag_interner: &GenericMapInterner, telemetry: &Telemetry,
) -> Vec<MetadataOperation> {
    let mut operations = Vec::with_capacity(tasks.len());
    for task in tasks {
        if task.pid == 0 {
            continue;
        }

        match tag_interner.try_intern(task.id.as_str()) {
            Some(container_id) => {
                let pid_entity_id = EntityId::ContainerPid(task.pid);
                let container_entity_id = EntityId::Container(container_id.into());
                operations.push(MetadataOperation::add_alias(pid_entity_id, container_entity_id));
            }
            None => {
                telemetry.intern_failed_total().increment(1);
                warn!(
                    namespace,
                    container_id = task.id,
                    container_task_pid = task.pid,
                    "Failed to intern container ID. Container ID/task PID link will not be created."
                );
            }
        }
    }

    operations
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use containerd_protos::v1::types::Status;

    use super::*;
    use crate::workload::{helpers::OneOrMany, MetadataAction};

    fn task(id: &str, pid: u32, status: Status) -> Process {
        Process {
            id: id.to_string(),
            pid,
            status: status as i32,
            ..Default::default()
        }
    }

    #[test]
    fn task_alias_operations_alias_the_main_pid_of_each_task() {
        let interner = GenericMapInterner::new(NonZeroUsize::new(4096).unwrap());
        let tasks = vec![
            task("running", 100, Status::Running),
            task("created", 101, Status::Created),
            task("paused", 102, Status::Paused),
            task("stopped", 103, Status::Stopped),
            task("no-pid", 0, Status::Unknown),
        ];

        let aliases: Vec<_> = task_alias_operations(tasks, "test", &interner, &Telemetry::new("test"))
            .into_iter()
            .map(|operation| match operation.actions {
                OneOrMany::One(MetadataAction::AddAlias { target_entity_id }) => {
                    (operation.entity_id, target_entity_id)
                }
                actions => panic!("expected one alias action, got {actions:?}"),
            })
            .collect();

        assert_eq!(
            aliases,
            vec![
                (EntityId::ContainerPid(100), EntityId::Container("running".into())),
                (EntityId::ContainerPid(101), EntityId::Container("created".into())),
                (EntityId::ContainerPid(102), EntityId::Container("paused".into())),
                (EntityId::ContainerPid(103), EntityId::Container("stopped".into())),
            ]
        );
    }
}
