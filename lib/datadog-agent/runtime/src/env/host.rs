use async_trait::async_trait;
use saluki_core::accounting::{ComponentRegistry, MemoryBounds, MemoryBoundsBuilder};
use saluki_env::HostProvider;
use saluki_error::{generic_error, GenericError};

use crate::env::{root_provider_id, ResolvedEnvironmentProvider};

/// Datadog Agent-based host provider.
///
/// This provider reports the hostname from the environment values that the Datadog Agent resolved. The hostname is
/// empty when the Datadog Agent runs as a sidecar, such as on ECS Fargate.
#[derive(Clone)]
pub struct RemoteAgentHostProvider {
    resolved_environment: ResolvedEnvironmentProvider,
}

impl RemoteAgentHostProvider {
    /// Creates a new `RemoteAgentHostProvider` that reports the hostname from `resolved_environment`.
    pub fn new(resolved_environment: ResolvedEnvironmentProvider, component_registry: &ComponentRegistry) -> Self {
        let host_provider = Self { resolved_environment };

        let host_provider_id = root_provider_id().child("host").child("remote_agent");
        let mut bounds_builder = component_registry.bounds_builder(&host_provider_id);
        host_provider.specify_bounds(&mut bounds_builder);

        host_provider
    }
}

#[async_trait]
impl HostProvider for RemoteAgentHostProvider {
    type Error = GenericError;

    /// Returns the hostname that the Datadog Agent resolved.
    ///
    /// # Errors
    ///
    /// If the Datadog Agent hasn't sent its resolved environment, or didn't resolve a hostname, an error is returned.
    async fn get_hostname(&self) -> Result<String, Self::Error> {
        self.resolved_environment
            .current()
            .and_then(|env| env.hostname().map(String::from))
            .ok_or_else(|| {
                generic_error!(
                    "The Datadog Agent didn't provide a hostname in its resolved environment. Check that the Datadog \
                     Agent is running and reachable."
                )
            })
    }
}

impl MemoryBounds for RemoteAgentHostProvider {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder.minimum().with_single_value::<Self>("component struct");
    }
}
