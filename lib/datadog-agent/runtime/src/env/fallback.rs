//! Fallbacks for a Datadog Agent that doesn't serve `GetResolvedEnvironment`.
//!
//! This exists only for the development skew between saluki `main` and the pinned Datadog Agent nightly, which CI runs
//! against. Remove this module, and the callers that check
//! [`ResolvedEnvironmentProvider::is_unsupported`][super::ResolvedEnvironmentProvider::is_unsupported], once the pinned
//! Datadog Agent serves `GetResolvedEnvironment`.

use async_trait::async_trait;
use datadog_agent_commons::ipc::{client::RemoteAgentClient, config::RemoteAgentClientConfiguration};
use saluki_core::accounting::{ComponentRegistry, MemoryBounds, MemoryBoundsBuilder};
use saluki_env::{host::providers::BoxedHostProvider, HostProvider};
use saluki_error::GenericError;
use tokio::sync::OnceCell;

use crate::env::root_provider_id;

/// Creates a host provider that gets the hostname with `GetHostname`, as before `GetResolvedEnvironment` existed.
///
/// # Errors
///
/// If the client can't connect to the Datadog Agent, an error is returned.
pub(super) async fn host_provider(
    client_config: &RemoteAgentClientConfiguration, component_registry: &ComponentRegistry,
) -> Result<BoxedHostProvider, GenericError> {
    let provider = GetHostnameProvider {
        client: RemoteAgentClient::connect(client_config).await?,
        cached_hostname: OnceCell::new(),
    };

    let provider_id = root_provider_id().child("host").child("remote_agent");
    let mut bounds_builder = component_registry.bounds_builder(&provider_id);
    provider.specify_bounds(&mut bounds_builder);

    Ok(BoxedHostProvider::from_provider(provider))
}

/// Gets the hostname from the Datadog Agent with `GetHostname`, once.
#[derive(Clone)]
struct GetHostnameProvider {
    client: RemoteAgentClient,
    cached_hostname: OnceCell<String>,
}

#[async_trait]
impl HostProvider for GetHostnameProvider {
    type Error = GenericError;

    async fn get_hostname(&self) -> Result<String, Self::Error> {
        self.cached_hostname
            .get_or_try_init(|| {
                let mut client = self.client.clone();
                async move { client.get_hostname().await }
            })
            .await
            .cloned()
    }
}

impl MemoryBounds for GetHostnameProvider {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder.minimum().with_single_value::<Self>("component struct");
    }
}
