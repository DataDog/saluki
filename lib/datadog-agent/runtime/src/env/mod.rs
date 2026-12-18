//! Environment providers backed by the Datadog Agent.
//!
//! [`RemoteAgentEnvironmentProvider`] gives a remote agent its hostname, autodiscovery events, and workload metadata.
//! In connected mode, each of those comes from the Datadog Agent over its own connection. In standalone mode, the
//! hostname is fixed and the rest is unavailable.

use std::{future::Future, num::NonZeroUsize, path::PathBuf, time::Duration};

use datadog_agent_commons::ipc::config::RemoteAgentClientConfiguration;
use saluki_core::accounting::ComponentRegistry;
use saluki_core::health::HealthRegistry;
use saluki_core::runtime::Supervisor;
use saluki_core::support::SubsystemIdentifier;
use saluki_env::{
    autodiscovery::providers::BoxedAutodiscoveryProvider,
    features::{Feature, FeatureDetector},
    host::providers::{BoxedHostProvider, FixedHostProvider},
    EnvironmentProvider,
};
use saluki_error::{generic_error, GenericError};
use tracing::{debug, warn};

use crate::facade::AuthoritativeConfiguration;

mod autodiscovery;
pub use self::autodiscovery::RemoteAgentAutodiscoveryProvider;

mod fallback;

mod host;
pub use self::host::RemoteAgentHostProvider;

mod resolved;
pub(crate) use self::resolved::fetch_resolved_environment;
pub use self::resolved::{InstallInfo, ResolvedEnvironment, ResolvedEnvironmentProvider, ResolvedEnvironmentWorker};

mod workload;
pub use self::workload::RemoteAgentWorkloadProvider;

// SAFETY: The value is demonstrably not zero.
const DEFAULT_STRING_INTERNER_SIZE_BYTES: NonZeroUsize = NonZeroUsize::new(512 * 1024).unwrap();
const DEFAULT_CONTAINERD_CONNECTION_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_CONTAINERD_QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// The Datadog Agent's names for the platform features that a remote agent takes from it in connected mode.
///
/// A name that doesn't match what the Datadog Agent sends turns that feature off without an error, so these must match:
/// https://github.com/DataDog/datadog-agent/blob/d92d1f35a782d230bb2fc9ddbb0ef03c71893cca/pkg/config/env/environment_container_features.go
const AGENT_PLATFORM_FEATURES: [(&str, Feature); 3] = [
    ("ecsfargate", Feature::EcsFargate),
    ("ecsmanagedinstances", Feature::EcsManagedInstances),
    ("kubernetes", Feature::Kubernetes),
];

fn agent_platform_feature_mask() -> Feature {
    AGENT_PLATFORM_FEATURES
        .iter()
        .fold(Feature::none(), |mask, (_, feature)| mask | *feature)
}

/// Returns the platform features among the Datadog Agent's detected features.
fn agent_platform_features(env: &ResolvedEnvironment) -> Feature {
    AGENT_PLATFORM_FEATURES
        .iter()
        .filter(|(name, _)| env.has_feature(name))
        .fold(Feature::none(), |features, (_, feature)| features | *feature)
}

pub(crate) fn root_provider_id() -> SubsystemIdentifier {
    SubsystemIdentifier::from_segments(["env_provider"])
}

/// Settings for the host provider.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct HostSettings {
    /// Hostname to report, if one is configured explicitly.
    ///
    /// Used only in standalone mode, where it's reported as-is. When it's absent or empty, the provider reports an
    /// empty hostname and data is sent without a host, as the Datadog Agent does in sidecar deployments such as ECS
    /// Fargate. In connected mode, the hostname comes from the Datadog Agent, which applies its own `hostname` setting,
    /// so this is unused.
    pub hostname: Option<String>,
}

/// Settings for the workload provider.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct WorkloadSettings {
    /// Size, in bytes, of the string interner shared by the workload metadata collectors.
    ///
    /// The interner holds the entity IDs and tags received from the Datadog Agent and container runtimes. Hosts with
    /// many containers may need to increase it. Defaults to 512 KiB.
    pub string_interner_size_bytes: NonZeroUsize,

    /// Path to the containerd gRPC socket, if one is configured explicitly.
    ///
    /// Defaults to `None`, which probes the well-known socket paths.
    pub containerd_socket_path: Option<PathBuf>,

    /// Timeout for establishing a containerd gRPC connection. Defaults to 1 second.
    pub containerd_connection_timeout: Duration,

    /// Per-RPC timeout for containerd API calls. Defaults to 5 seconds.
    pub containerd_query_timeout: Duration,

    /// Root of the procfs filesystem to read container processes from, if one is configured explicitly.
    ///
    /// Defaults to `None`, which detects the root automatically.
    pub proc_root: Option<PathBuf>,

    /// Root of the cgroupfs filesystem to read container cgroups from, if one is configured explicitly.
    ///
    /// Defaults to `None`, which detects the root automatically.
    pub cgroup_root: Option<PathBuf>,
}

impl WorkloadSettings {
    /// Creates a new `WorkloadSettings` with the given string interner size, and every other setting at its default.
    pub fn new(string_interner_size_bytes: NonZeroUsize) -> Self {
        Self {
            string_interner_size_bytes,
            ..Self::default()
        }
    }
}

impl Default for WorkloadSettings {
    fn default() -> Self {
        Self {
            string_interner_size_bytes: DEFAULT_STRING_INTERNER_SIZE_BYTES,
            containerd_socket_path: None,
            containerd_connection_timeout: DEFAULT_CONTAINERD_CONNECTION_TIMEOUT,
            containerd_query_timeout: DEFAULT_CONTAINERD_QUERY_TIMEOUT,
            proc_root: None,
            cgroup_root: None,
        }
    }
}

/// Environment provider for a remote agent.
///
/// This environment provider is designed for a remote agent's normal deployment environment, which is running alongside
/// the Datadog Agent. The underlying providers communicate directly with the Datadog Agent to receive information such
/// as the hostname, entity tags, workload metadata events, and more.
///
/// # Opting out for testing/benchmarking
///
/// In order to facilitate testing/benchmarking where running the Datadog Agent isn't desirable, the provider runs in
/// standalone mode when the configuration is standalone.
///
/// This effectively disables origin enrichment (no entity tags) and causes metrics to be tagged with a fixed hostname.
#[derive(Clone)]
pub struct RemoteAgentEnvironmentProvider {
    client_config: Option<RemoteAgentClientConfiguration>,
    host_provider: BoxedHostProvider,
    workload_provider: Option<RemoteAgentWorkloadProvider>,
    autodiscovery_provider: Option<BoxedAutodiscoveryProvider>,
    resolved_environment: Option<ResolvedEnvironmentProvider>,
    features: FeatureDetector,
    health_registry: HealthRegistry,
}

impl RemoteAgentEnvironmentProvider {
    /// Creates a `RemoteAgentEnvironmentProvider` from the given configuration, along with the [`Supervisor`] that
    /// drives the provider's background work, if it has any.
    ///
    /// In connected mode, the hostname and the platform features (ECS Fargate, ECS Managed Instances, and Kubernetes)
    /// come from `resolved_environment`, which holds the environment values that the Datadog Agent resolved. The
    /// platform features are read once, here: if the first fetch of the resolved environment failed, they're detected
    /// locally instead, and a later fetch doesn't change them. The
    /// workload and autodiscovery providers each open their own connection to the Datadog Agent, and the supervisor
    /// drives them. The autodiscovery provider doesn't stream events from the Datadog Agent until something subscribes
    /// to it.
    ///
    /// In standalone mode, `resolved_environment` is unused. The provider reports the configured hostname (empty if
    /// none is configured), detects the platform features from environment variables, everything else is a no-op, and
    /// no supervisor is returned.
    ///
    /// # Errors
    ///
    /// If any of the underlying providers can't be created, or `resolved_environment` is `None` in connected mode, an
    /// error is returned.
    pub async fn from_authoritative<C>(
        config: &C, resolved_environment: Option<ResolvedEnvironmentProvider>, component_registry: &ComponentRegistry,
        health_registry: &HealthRegistry,
    ) -> Result<(Self, Option<Supervisor>), GenericError>
    where
        C: AuthoritativeConfiguration,
    {
        if config.is_standalone() {
            let env = Self::standalone(&config.host(), health_registry);
            Ok((env, None))
        } else {
            let client_config = config.client_configuration()?;
            let resolved_environment = resolved_environment
                .ok_or_else(|| generic_error!("Connected mode requires the Datadog Agent's resolved environment."))?;
            let (env, env_supervisor) = Self::connected(
                &config.workload(),
                client_config,
                resolved_environment,
                component_registry,
                health_registry,
            )
            .await?;
            Ok((env, Some(env_supervisor)))
        }
    }

    fn standalone(settings: &HostSettings, health_registry: &HealthRegistry) -> Self {
        warn!("Running in standalone mode. Origin detection/enrichment and other features dependent upon the Datadog Agent will not be available.");

        // An absent hostname and an empty one both mean "hostless". This matches the Datadog Agent in sidecar
        // deployments, such as ECS Fargate, where the Agent resolves an empty hostname and sends data with no host. See
        // `fromFargate` and `IsSidecar` in the Agent:
        // https://github.com/DataDog/datadog-agent/blob/ecdf6b97d143dc18a922bebdec24f69058942fb4/pkg/util/hostname/common.go#L75-L82
        // https://github.com/DataDog/datadog-agent/blob/ecdf6b97d143dc18a922bebdec24f69058942fb4/pkg/util/fargate/detection.go#L15-L29
        let hostname = settings.hostname.clone().unwrap_or_default();

        // Without a workload provider, nothing collects container metadata, so only the platform features apply.
        let features = FeatureDetector::for_feature(
            None,
            Feature::AzureAppServicesExtension
                | Feature::EcsFargate
                | Feature::EcsManagedInstances
                | Feature::Kubernetes,
        );

        Self {
            client_config: None,
            host_provider: BoxedHostProvider::from_provider(FixedHostProvider::new(hostname)),
            workload_provider: None,
            autodiscovery_provider: None,
            resolved_environment: None,
            features,
            health_registry: health_registry.clone(),
        }
    }

    async fn connected(
        settings: &WorkloadSettings, client_config: RemoteAgentClientConfiguration,
        resolved_environment: ResolvedEnvironmentProvider, component_registry: &ComponentRegistry,
        health_registry: &HealthRegistry,
    ) -> Result<(Self, Supervisor), GenericError> {
        let mut env_supervisor = Supervisor::new("env-provider")?;

        let host_provider = if resolved_environment.is_unsupported() {
            fallback::host_provider(&client_config, component_registry).await?
        } else {
            BoxedHostProvider::from_provider(RemoteAgentHostProvider::new(
                resolved_environment.clone(),
                component_registry,
            ))
        };

        // The Datadog Agent is the authority for the platform features. The rest describe what this process can reach,
        // such as the containerd socket and the host-mapped filesystems, so they're detected locally.
        let mut features = FeatureDetector::automatic(settings.containerd_socket_path.clone());
        match resolved_environment.current() {
            Some(env) => {
                features = features.with_features_from(agent_platform_feature_mask(), agent_platform_features(&env));
            }
            None => debug!(
                "The Datadog Agent's resolved environment isn't available. Detecting the platform features locally."
            ),
        }

        let (workload_provider, workload_supervisor) =
            RemoteAgentWorkloadProvider::new(settings, &client_config, &features, component_registry, health_registry)
                .await?;
        env_supervisor.add_worker(workload_supervisor);

        let (autodiscovery_provider, autodiscovery_supervisor) =
            RemoteAgentAutodiscoveryProvider::new(&client_config).await?;
        env_supervisor.add_worker(autodiscovery_supervisor);

        let env = Self {
            client_config: Some(client_config),
            host_provider,
            workload_provider: Some(workload_provider),
            autodiscovery_provider: Some(BoxedAutodiscoveryProvider::from_provider(autodiscovery_provider)),
            resolved_environment: Some(resolved_environment),
            features,
            health_registry: health_registry.clone(),
        };

        Ok((env, env_supervisor))
    }

    /// Returns the configuration for connecting to the Datadog Agent, or `None` in standalone mode.
    pub fn client_configuration(&self) -> Option<&RemoteAgentClientConfiguration> {
        self.client_config.as_ref()
    }

    /// Returns the environment values that the Datadog Agent resolved, or `None` in standalone mode.
    pub fn resolved_environment(&self) -> Option<&ResolvedEnvironmentProvider> {
        self.resolved_environment.as_ref()
    }

    /// Returns a future that resolves once the environment provider's background subsystems are ready.
    ///
    /// Specifically, this waits for the workload provider's metadata aggregator and collectors to become ready, which
    /// ensures that origin detection and entity tagging are operational before the caller begins processing data. In
    /// standalone mode -- where there is no workload provider -- the returned future resolves immediately.
    pub fn wait_for_ready(&self) -> impl Future<Output = ()> + Send + 'static {
        let health_registry = self.health_registry.clone();
        let has_workload_provider = self.workload_provider.is_some();
        async move {
            if has_workload_provider {
                health_registry.all_ready_under(root_provider_id()).await;
            }
        }
    }
}

impl EnvironmentProvider for RemoteAgentEnvironmentProvider {
    type Host = BoxedHostProvider;
    type Workload = Option<RemoteAgentWorkloadProvider>;
    type AutodiscoveryProvider = Option<BoxedAutodiscoveryProvider>;

    fn host(&self) -> &Self::Host {
        &self.host_provider
    }

    fn workload(&self) -> &Self::Workload {
        &self.workload_provider
    }

    fn autodiscovery(&self) -> &Self::AutodiscoveryProvider {
        &self.autodiscovery_provider
    }

    fn features(&self) -> &FeatureDetector {
        &self.features
    }
}

#[cfg(test)]
mod tests {
    use datadog_protos::agent as proto;
    use saluki_env::HostProvider as _;

    use super::*;

    fn resolved(hostname: Option<&str>, detected_features: &[&str]) -> ResolvedEnvironment {
        ResolvedEnvironment::from(proto::ResolvedEnvironment {
            host: Some(proto::HostEnvironment {
                hostname: hostname.map(String::from),
                hostname_provider: None,
            }),
            deployment: Some(proto::DeploymentEnvironment {
                detected_features: detected_features.iter().map(|name| name.to_string()).collect(),
                is_sidecar: None,
            }),
            ..Default::default()
        })
    }

    async fn connected_hostname(env: Option<ResolvedEnvironment>) -> Result<String, GenericError> {
        let provider = ResolvedEnvironmentProvider::fixed(env);
        RemoteAgentHostProvider::new(provider, &ComponentRegistry::default())
            .get_hostname()
            .await
    }

    #[tokio::test]
    async fn connected_reports_the_hostname_that_the_agent_resolved() {
        let hostname = connected_hostname(Some(resolved(Some("agent-host"), &[]))).await;
        assert_eq!(hostname.unwrap(), "agent-host");
    }

    #[tokio::test]
    async fn connected_reports_the_empty_hostname_of_a_sidecar() {
        let hostname = connected_hostname(Some(resolved(Some(""), &["ecsfargate"]))).await;
        assert_eq!(hostname.unwrap(), "");
    }

    #[tokio::test]
    async fn connected_without_a_resolved_hostname_fails() {
        assert!(connected_hostname(None).await.is_err());
        assert!(connected_hostname(Some(resolved(None, &[]))).await.is_err());
    }

    #[test]
    fn platform_features_come_from_the_agent_feature_names() {
        let env = resolved(Some("host"), &["containerd", "docker", "ecsfargate", "kubernetes"]);
        assert_eq!(agent_platform_features(&env), Feature::EcsFargate | Feature::Kubernetes);

        let env = resolved(Some("host"), &["ecsmanagedinstances"]);
        assert_eq!(agent_platform_features(&env), Feature::EcsManagedInstances);

        assert_eq!(agent_platform_features(&resolved(Some("host"), &[])), Feature::none());
        assert_eq!(
            agent_platform_feature_mask(),
            Feature::EcsFargate | Feature::EcsManagedInstances | Feature::Kubernetes
        );
    }

    async fn standalone_hostname(hostname: Option<&str>) -> String {
        let settings = HostSettings {
            hostname: hostname.map(String::from),
        };
        let env = RemoteAgentEnvironmentProvider::standalone(&settings, &HealthRegistry::new());
        assert!(env.client_configuration().is_none());
        env.host().get_hostname().await.unwrap()
    }

    #[tokio::test]
    async fn standalone_reports_the_configured_hostname() {
        assert_eq!(standalone_hostname(Some("standalone-host")).await, "standalone-host");
    }

    #[tokio::test]
    async fn standalone_without_a_hostname_is_hostless() {
        assert_eq!(standalone_hostname(None).await, "");
    }

    #[tokio::test]
    async fn standalone_with_an_empty_hostname_is_hostless() {
        assert_eq!(standalone_hostname(Some("")).await, "");
    }
}
