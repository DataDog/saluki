//! Environment values that the Datadog Agent resolves.
//!
//! The Datadog Agent resolves some values from its configuration, with a fallback to discovery of the environment: the
//! hostname, the Kubernetes cluster name and ID, the detected features, and so on. A remote agent gets all of these from
//! one RPC, `GetResolvedEnvironment`, rather than resolving them again on its own.
//!
//! [`ResolvedEnvironmentProvider`] holds the latest result. [`ResolvedEnvironmentWorker`] keeps it current:
//!
//! - It fetches again each time the remote agent registers again, for example after the Datadog Agent restarted.
//! - The Datadog Agent only caches a cluster ID that it resolved successfully, so while the Kubernetes cluster ID is
//!   missing, the worker fetches again with a backoff, for a bounded number of attempts.
//!
//! Each fetch has a deadline, and retries failed attempts until the deadline passes. A Datadog Agent that doesn't
//! implement the RPC fails the fetch right away.

use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use async_trait::async_trait;
use datadog_agent_commons::ipc::{
    client::RemoteAgentClient,
    session::{SessionId, SessionIdHandle},
};
use datadog_protos::agent as proto;
use saluki_common::sync::shutdown::ShutdownHandle;
use saluki_core::runtime::{InitializationError, Supervisable, SupervisorFuture};
use tokio::{
    pin, select,
    sync::{watch, Mutex},
    time::{sleep, timeout, Instant},
};
use tonic::{Code, Status};
use tracing::{debug, info, warn};

const RESOLVED_ENVIRONMENT_WORKER_NAME: &str = "resolved-environment";

/// How long a single fetch attempt can take.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a fetch retries failed attempts before it gives up.
const FETCH_DEADLINE: Duration = Duration::from_secs(30);

/// The delay before the first retry of a failed attempt. It doubles for each retry, up to [`FETCH_MAX_BACKOFF`].
const FETCH_INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const FETCH_MAX_BACKOFF: Duration = Duration::from_secs(5);

/// The delay before the first fetch for a missing cluster ID. It doubles for each fetch, up to
/// [`CLUSTER_ID_MAX_BACKOFF`].
const CLUSTER_ID_INITIAL_BACKOFF: Duration = Duration::from_secs(30);
const CLUSTER_ID_MAX_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// The number of fetches for a missing cluster ID after a registration. With the backoff above, the last one happens
/// about an hour after the registration.
const CLUSTER_ID_MAX_ATTEMPTS: u32 = 10;

/// Environment values that the Datadog Agent resolved.
///
/// Each value is `None` when the Datadog Agent didn't resolve it, or doesn't know it. A value that is present but empty
/// means that the Datadog Agent resolved it to empty: for example, the hostname of a sidecar.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ResolvedEnvironment {
    hostname: Option<String>,
    hostname_provider: Option<String>,
    kubernetes: bool,
    cluster_name: Option<String>,
    cluster_id: Option<String>,
    detected_features: Vec<String>,
    is_sidecar: Option<bool>,
    agent_version: Option<String>,
    agent_flavor: Option<String>,
    static_tags: Vec<String>,
    install_info: Option<InstallInfo>,
}

/// The install signature of the Datadog Agent.
///
/// The Datadog Agent takes it from its `apm_config.install_*` settings when any of them is set, and then a field is
/// `None` when its setting isn't set. Otherwise, it takes it from its `install.json` file.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InstallInfo {
    /// A random UUID that identifies the installation.
    pub install_id: Option<String>,

    /// How the Datadog Agent was installed, such as `manual` or `docker_manual`.
    pub install_type: Option<String>,

    /// When the installation happened, in seconds since the Unix epoch.
    pub install_time: Option<u64>,
}

impl From<proto::InstallInfo> for InstallInfo {
    /// Converts the install signature. A negative install time is treated as absent.
    fn from(install: proto::InstallInfo) -> Self {
        Self {
            install_id: install.install_id,
            install_type: install.install_type,
            install_time: install.install_time.and_then(|time| u64::try_from(time).ok()),
        }
    }
}

impl ResolvedEnvironment {
    /// Returns the hostname that the Datadog Agent uses.
    pub fn hostname(&self) -> Option<&str> {
        self.hostname.as_deref()
    }

    /// Returns the name of the source that the hostname came from, such as `configuration` or `aws`.
    pub fn hostname_provider(&self) -> Option<&str> {
        self.hostname_provider.as_deref()
    }

    /// Returns `true` if the Datadog Agent runs on Kubernetes.
    pub fn is_kubernetes(&self) -> bool {
        self.kubernetes
    }

    /// Returns the Kubernetes cluster name, as the value of the `kube_cluster_name` tag.
    pub fn cluster_name(&self) -> Option<&str> {
        self.cluster_name.as_deref()
    }

    /// Returns the Kubernetes cluster ID, as the value of the `orch_cluster_id` tag.
    pub fn cluster_id(&self) -> Option<&str> {
        self.cluster_id.as_deref()
    }

    /// Returns the features that the Datadog Agent detected, such as `kubernetes` or `eksfargate`, in sorted order.
    pub fn detected_features(&self) -> &[String] {
        &self.detected_features
    }

    /// Returns `true` if the Datadog Agent detected the given feature.
    pub fn has_feature(&self, feature: &str) -> bool {
        self.detected_features.iter().any(|detected| detected == feature)
    }

    /// Returns whether the Datadog Agent runs as a sidecar, as on ECS Fargate or EKS Fargate.
    pub fn is_sidecar(&self) -> Option<bool> {
        self.is_sidecar
    }

    /// Returns the version of the Datadog Agent.
    pub fn agent_version(&self) -> Option<&str> {
        self.agent_version.as_deref()
    }

    /// Returns the flavor of the Datadog Agent, such as `agent`.
    pub fn agent_flavor(&self) -> Option<&str> {
        self.agent_flavor.as_deref()
    }

    /// Returns the static tags that the Datadog Agent attaches to the data it sends, as `key:value` strings.
    ///
    /// Only some environments, such as sidecars, have static tags.
    pub fn static_tags(&self) -> &[String] {
        &self.static_tags
    }

    /// Returns the install signature of the Datadog Agent, or `None` if the Datadog Agent couldn't read or create it.
    pub fn install_info(&self) -> Option<&InstallInfo> {
        self.install_info.as_ref()
    }

    /// Returns `true` if the Datadog Agent runs in Kubernetes but hasn't resolved the cluster ID yet.
    fn is_missing_cluster_id(&self) -> bool {
        self.kubernetes && self.cluster_id.is_none()
    }
}

impl From<proto::ResolvedEnvironment> for ResolvedEnvironment {
    fn from(env: proto::ResolvedEnvironment) -> Self {
        let host = env.host.unwrap_or_default();
        let (is_kubernetes, kubernetes) = match env.kubernetes {
            Some(kubernetes) => (true, kubernetes),
            None => (false, Default::default()),
        };
        let deployment = env.deployment.unwrap_or_default();
        let agent = env.agent.unwrap_or_default();

        Self {
            hostname: host.hostname,
            hostname_provider: host.hostname_provider,
            kubernetes: is_kubernetes,
            cluster_name: kubernetes.cluster_name,
            cluster_id: kubernetes.cluster_id,
            detected_features: deployment.detected_features,
            is_sidecar: deployment.is_sidecar,
            agent_version: agent.version,
            agent_flavor: agent.flavor,
            static_tags: env.static_tags,
            install_info: env.install.map(InstallInfo::from),
        }
    }
}

/// Fetches the resolved environment, so that tests can stand in for the Datadog Agent.
#[async_trait]
trait ResolvedEnvironmentSource: Send + Sync {
    async fn fetch(&self) -> Result<ResolvedEnvironment, Status>;
}

#[async_trait]
impl ResolvedEnvironmentSource for RemoteAgentClient {
    async fn fetch(&self) -> Result<ResolvedEnvironment, Status> {
        self.get_resolved_environment().await.map(ResolvedEnvironment::from)
    }
}

/// Holds the latest environment values that the Datadog Agent resolved.
///
/// The provider is empty until the first fetch succeeds. Use [`subscribe`](Self::subscribe) to learn about values
/// that arrive later, such as a cluster ID that the Datadog Agent resolves after startup.
#[derive(Clone)]
pub struct ResolvedEnvironmentProvider {
    latest: watch::Receiver<Option<Arc<ResolvedEnvironment>>>,
    unsupported: Arc<AtomicBool>,
}

impl ResolvedEnvironmentProvider {
    /// Returns the latest resolved environment, or `None` if no fetch has succeeded yet.
    pub fn current(&self) -> Option<Arc<ResolvedEnvironment>> {
        self.latest.borrow().clone()
    }

    /// Returns a receiver that sees each resolved environment that differs from the previous one.
    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<ResolvedEnvironment>>> {
        self.latest.clone()
    }

    /// Returns `true` if the Datadog Agent answered that it doesn't implement `GetResolvedEnvironment`.
    ///
    /// Callers then fall back to their own discovery. Only `Unimplemented` counts: other errors and timeouts don't.
    ///
    /// This exists only for the development skew between saluki `main` and the pinned Datadog Agent nightly. Remove it,
    /// and the fallbacks that check it, once the pinned Datadog Agent serves `GetResolvedEnvironment`.
    pub fn is_unsupported(&self) -> bool {
        self.unsupported.load(Ordering::Relaxed)
    }

    /// Creates a provider that always holds `env`, and never changes.
    ///
    /// This is for tests that stand in for the Datadog Agent.
    #[cfg(any(test, feature = "test-util"))]
    pub fn fixed(env: Option<ResolvedEnvironment>) -> Self {
        let (_, latest) = watch::channel(env.map(Arc::new));
        Self {
            latest,
            unsupported: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a provider for a Datadog Agent that doesn't implement `GetResolvedEnvironment`.
    ///
    /// This is for tests that stand in for the Datadog Agent.
    #[cfg(any(test, feature = "test-util"))]
    pub fn unsupported() -> Self {
        let (_, latest) = watch::channel(None);
        Self {
            latest,
            unsupported: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl fmt::Debug for ResolvedEnvironmentProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedEnvironmentProvider")
            .field("current", &self.current())
            .finish()
    }
}

/// Fetches the resolved environment, and stores each result in the provider.
struct Fetcher {
    source: Box<dyn ResolvedEnvironmentSource>,
    latest: watch::Sender<Option<Arc<ResolvedEnvironment>>>,
    unsupported: Arc<AtomicBool>,
}

/// Why a fetch failed.
#[derive(Debug, Eq, PartialEq)]
enum FetchError {
    /// The Datadog Agent doesn't implement the RPC.
    Unimplemented,

    /// Every attempt failed or timed out until the deadline passed.
    DeadlineExceeded,
}

impl Fetcher {
    fn new(source: Box<dyn ResolvedEnvironmentSource>) -> (Self, ResolvedEnvironmentProvider) {
        let (latest, receiver) = watch::channel(None);
        let unsupported = Arc::new(AtomicBool::new(false));
        (
            Self {
                source,
                latest,
                unsupported: Arc::clone(&unsupported),
            },
            ResolvedEnvironmentProvider {
                latest: receiver,
                unsupported,
            },
        )
    }

    fn is_missing_cluster_id(&self) -> bool {
        self.latest
            .borrow()
            .as_ref()
            .is_some_and(|env| env.is_missing_cluster_id())
    }

    /// Fetches once, and stores the result if the fetch succeeds.
    async fn fetch_once(&self) -> Result<(), Status> {
        let env = match timeout(ATTEMPT_TIMEOUT, self.source.fetch()).await {
            Ok(Ok(env)) => env,
            Ok(Err(status)) => {
                if status.code() == Code::Unimplemented && !self.unsupported.swap(true, Ordering::Relaxed) {
                    info!("The Datadog Agent doesn't provide its resolved environment. Using local discovery instead.");
                }
                return Err(status);
            }
            Err(_) => return Err(Status::deadline_exceeded("fetch timed out")),
        };

        self.unsupported.store(false, Ordering::Relaxed);
        self.store(env);
        Ok(())
    }

    /// Fetches, retrying failed attempts with a backoff until [`FETCH_DEADLINE`] passes.
    async fn fetch_with_retries(&self) -> Result<(), FetchError> {
        let deadline = Instant::now() + FETCH_DEADLINE;
        let mut backoff = FETCH_INITIAL_BACKOFF;

        loop {
            match self.fetch_once().await {
                Ok(()) => return Ok(()),
                Err(status) if status.code() == Code::Unimplemented => return Err(FetchError::Unimplemented),
                Err(status) => {
                    if Instant::now() + backoff >= deadline {
                        warn!(error = %status, "Failed to fetch the resolved environment from the Datadog Agent. Giving up until the next registration.");
                        return Err(FetchError::DeadlineExceeded);
                    }

                    debug!(error = %status, ?backoff, "Failed to fetch the resolved environment from the Datadog Agent. Retrying.");
                    sleep(backoff).await;
                    backoff = (backoff * 2).min(FETCH_MAX_BACKOFF);
                }
            }
        }
    }

    /// Stores `env`, and notifies subscribers if it differs from the previous value.
    fn store(&self, env: ResolvedEnvironment) {
        self.latest.send_if_modified(|latest| {
            if latest.as_deref() == Some(&env) {
                return false;
            }

            info!(
                hostname = env.hostname(),
                hostname_provider = env.hostname_provider(),
                cluster_name = env.cluster_name(),
                cluster_id = env.cluster_id(),
                is_sidecar = env.is_sidecar(),
                agent_version = env.agent_version(),
                static_tags = ?env.static_tags(),
                "Received the resolved environment from the Datadog Agent."
            );
            *latest = Some(Arc::new(env));
            true
        });
    }
}

/// Fetches the resolved environment from the Datadog Agent for the first time.
///
/// `session_id` is the registration session, which must already be set. The fetch retries failed attempts until a
/// deadline passes. If it fails, the returned provider stays empty until a later fetch succeeds.
///
/// The returned worker keeps the provider current. It must be added to the supervision tree.
pub(crate) async fn fetch_resolved_environment(
    client: RemoteAgentClient, session_id: SessionIdHandle,
) -> (ResolvedEnvironmentProvider, ResolvedEnvironmentWorker) {
    fetch_from_source(Box::new(client), session_id).await
}

async fn fetch_from_source(
    source: Box<dyn ResolvedEnvironmentSource>, session_id: SessionIdHandle,
) -> (ResolvedEnvironmentProvider, ResolvedEnvironmentWorker) {
    let (fetcher, provider) = Fetcher::new(source);

    // Read the session before the fetch, so that a registration during the fetch makes the worker fetch again.
    let last_session_id = session_id.get();
    let _ = fetcher.fetch_with_retries().await;

    let worker = ResolvedEnvironmentWorker {
        fetcher: Arc::new(fetcher),
        session_id,
        last_session_id: Arc::new(Mutex::new(last_session_id)),
    };

    (provider, worker)
}

/// A worker that keeps a [`ResolvedEnvironmentProvider`] current.
///
/// It fetches the resolved environment again each time the remote agent registers again, and, while the Kubernetes
/// cluster ID is missing, with a backoff for a bounded number of attempts after each registration.
pub struct ResolvedEnvironmentWorker {
    fetcher: Arc<Fetcher>,
    session_id: SessionIdHandle,
    last_session_id: Arc<Mutex<Option<SessionId>>>,
}

#[async_trait]
impl Supervisable for ResolvedEnvironmentWorker {
    fn name(&self) -> &str {
        RESOLVED_ENVIRONMENT_WORKER_NAME
    }

    async fn initialize(&self, process_shutdown: ShutdownHandle) -> Result<SupervisorFuture, InitializationError> {
        let fetcher = Arc::clone(&self.fetcher);
        let session_id = self.session_id.clone();
        let last_session_id = Arc::clone(&self.last_session_id);

        Ok(Box::pin(async move {
            pin!(process_shutdown);
            select! {
                _ = &mut process_shutdown => {},
                _ = keep_current(&fetcher, &session_id, &last_session_id) => {},
            }
            Ok(())
        }))
    }
}

/// Fetches again on each new registration, and while the cluster ID is missing. Never returns.
async fn keep_current(fetcher: &Fetcher, session_id: &SessionIdHandle, last_session_id: &Mutex<Option<SessionId>>) {
    let mut cluster_id_attempts = 0;

    loop {
        let cluster_id_retry = fetcher
            .is_missing_cluster_id()
            .then(|| cluster_id_backoff(cluster_id_attempts))
            .flatten();
        let previous = last_session_id.lock().await.clone();

        select! {
            new_session_id = session_id.wait_for_new(previous.as_ref()) => {
                debug!(session_id = %new_session_id, "Registered with the Datadog Agent again. Fetching the resolved environment again.");
                *last_session_id.lock().await = Some(new_session_id);
                cluster_id_attempts = 0;
                let _ = fetcher.fetch_with_retries().await;
            }
            _ = sleep(cluster_id_retry.unwrap_or_default()), if cluster_id_retry.is_some() => {
                cluster_id_attempts += 1;
                debug!(attempt = cluster_id_attempts, "Fetching the resolved environment again for the missing Kubernetes cluster ID.");
                if let Err(e) = fetcher.fetch_once().await {
                    debug!(error = %e, "Failed to fetch the resolved environment for the missing Kubernetes cluster ID.");
                }
                if cluster_id_attempts == CLUSTER_ID_MAX_ATTEMPTS && fetcher.is_missing_cluster_id() {
                    info!("The Datadog Agent hasn't resolved the Kubernetes cluster ID. Not asking again until the next registration.");
                }
            }
        }
    }
}

/// Returns the delay before the next fetch for a missing cluster ID, or `None` once there are no attempts left.
fn cluster_id_backoff(attempts: u32) -> Option<Duration> {
    (attempts < CLUSTER_ID_MAX_ATTEMPTS).then(|| {
        CLUSTER_ID_INITIAL_BACKOFF
            .saturating_mul(2u32.saturating_pow(attempts))
            .min(CLUSTER_ID_MAX_BACKOFF)
    })
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex as StdMutex,
        },
    };

    use saluki_core::runtime::test_util::TestSupervisor;

    use super::*;

    /// A stand-in for the Datadog Agent that answers each fetch with the next scripted result.
    ///
    /// Once the script runs out, it repeats the last result.
    #[derive(Clone, Default)]
    struct FakeSource {
        script: Arc<StdMutex<VecDeque<Result<ResolvedEnvironment, Status>>>>,
        last: Arc<StdMutex<Option<Result<ResolvedEnvironment, Status>>>>,
        fetches: Arc<AtomicUsize>,
    }

    impl FakeSource {
        fn new(script: impl IntoIterator<Item = Result<ResolvedEnvironment, Status>>) -> Self {
            Self {
                script: Arc::new(StdMutex::new(script.into_iter().collect())),
                ..Self::default()
            }
        }

        fn push(&self, result: Result<ResolvedEnvironment, Status>) {
            self.script.lock().unwrap().push_back(result);
        }

        fn fetches(&self) -> usize {
            self.fetches.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ResolvedEnvironmentSource for FakeSource {
        async fn fetch(&self) -> Result<ResolvedEnvironment, Status> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            let next = self.script.lock().unwrap().pop_front();
            let mut last = self.last.lock().unwrap();
            if let Some(next) = next {
                *last = Some(next);
            }
            last.clone()
                .unwrap_or_else(|| Err(Status::unavailable("no scripted result")))
        }
    }

    fn env(hostname: &str) -> ResolvedEnvironment {
        ResolvedEnvironment {
            hostname: Some(hostname.to_string()),
            ..Default::default()
        }
    }

    fn kubernetes_env(cluster_id: Option<&str>) -> ResolvedEnvironment {
        ResolvedEnvironment {
            hostname: Some("node-a".to_string()),
            kubernetes: true,
            cluster_id: cluster_id.map(String::from),
            detected_features: vec!["kubernetes".to_string()],
            ..Default::default()
        }
    }

    fn registered(session_id: &str) -> SessionIdHandle {
        let handle = SessionIdHandle::empty();
        handle.update(Some(SessionId::new(session_id).unwrap()));
        handle
    }

    /// Runs the worker under a supervisor until the supervisor shuts down.
    async fn run_worker(worker: ResolvedEnvironmentWorker) -> TestSupervisor {
        TestSupervisor::start_with("test-root", |root| root.add_worker(worker)).await
    }

    /// Lets spawned tasks run until they block, without advancing the paused clock.
    async fn settle() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn conversion_keeps_absent_and_empty_values_apart() {
        let env = ResolvedEnvironment::from(proto::ResolvedEnvironment {
            host: Some(proto::HostEnvironment {
                hostname: Some(String::new()),
                hostname_provider: None,
            }),
            kubernetes: Some(proto::KubernetesEnvironment {
                cluster_name: Some("prod".to_string()),
                cluster_id: None,
            }),
            deployment: Some(proto::DeploymentEnvironment {
                detected_features: vec!["eksfargate".to_string(), "kubernetes".to_string()],
                is_sidecar: Some(true),
            }),
            agent: None,
            install: Some(proto::InstallInfo {
                install_id: Some("id-1".to_string()),
                install_type: Some("manual".to_string()),
                install_time: Some(1_700_000_000),
            }),
            static_tags: vec!["kube_distribution:eks".to_string()],
        });

        assert_eq!(env.hostname(), Some(""));
        assert_eq!(env.hostname_provider(), None);
        assert!(env.is_kubernetes());
        assert_eq!(env.cluster_name(), Some("prod"));
        assert_eq!(env.cluster_id(), None);
        assert_eq!(env.is_sidecar(), Some(true));
        assert!(env.has_feature("eksfargate"));
        assert!(!env.has_feature("ecsfargate"));
        assert_eq!(env.agent_version(), None);
        assert_eq!(env.static_tags(), ["kube_distribution:eks"]);
        assert_eq!(
            env.install_info(),
            Some(&InstallInfo {
                install_id: Some("id-1".to_string()),
                install_type: Some("manual".to_string()),
                install_time: Some(1_700_000_000),
            })
        );
        assert!(env.is_missing_cluster_id());
    }

    #[test]
    fn install_info_keeps_partial_fields_and_drops_a_negative_time() {
        let partial = InstallInfo::from(proto::InstallInfo {
            install_id: Some("id-1".to_string()),
            install_type: None,
            install_time: Some(-1),
        });

        assert_eq!(
            partial,
            InstallInfo {
                install_id: Some("id-1".to_string()),
                install_type: None,
                install_time: None,
            }
        );
    }

    #[test]
    fn conversion_of_an_empty_reply_resolves_nothing() {
        let env = ResolvedEnvironment::from(proto::ResolvedEnvironment::default());

        assert_eq!(env, ResolvedEnvironment::default());
        assert!(!env.is_kubernetes());
        assert!(!env.is_missing_cluster_id());
    }

    #[test]
    fn cluster_id_backoff_doubles_up_to_a_cap_and_stops() {
        let delays: Vec<_> = (0..=CLUSTER_ID_MAX_ATTEMPTS).map(cluster_id_backoff).collect();
        assert_eq!(delays[0], Some(Duration::from_secs(30)));
        assert_eq!(delays[1], Some(Duration::from_secs(60)));
        assert_eq!(delays[4], Some(Duration::from_secs(480)));
        assert_eq!(delays[5], Some(CLUSTER_ID_MAX_BACKOFF));
        assert_eq!(
            delays[CLUSTER_ID_MAX_ATTEMPTS as usize - 1],
            Some(CLUSTER_ID_MAX_BACKOFF)
        );
        assert_eq!(delays[CLUSTER_ID_MAX_ATTEMPTS as usize], None);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_fetch_retries_until_it_succeeds() {
        let source = FakeSource::new([
            Err(Status::unavailable("starting")),
            Err(Status::unavailable("starting")),
            Ok(env("host-a")),
        ]);

        let (provider, _worker) = fetch_from_source(Box::new(source.clone()), registered("s1")).await;

        assert_eq!(source.fetches(), 3);
        assert_eq!(provider.current().unwrap().hostname(), Some("host-a"));
    }

    #[tokio::test(start_paused = true)]
    async fn initial_fetch_gives_up_at_the_deadline() {
        let source = FakeSource::new([Err(Status::unavailable("down"))]);
        let started = Instant::now();

        let (provider, _worker) = fetch_from_source(Box::new(source.clone()), registered("s1")).await;

        assert!(provider.current().is_none());
        assert!(started.elapsed() <= FETCH_DEADLINE);
        assert!(source.fetches() > 1);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_fetch_times_out_a_hung_attempt() {
        struct HungSource;

        #[async_trait]
        impl ResolvedEnvironmentSource for HungSource {
            async fn fetch(&self) -> Result<ResolvedEnvironment, Status> {
                std::future::pending().await
            }
        }

        let started = Instant::now();
        let (provider, _worker) = fetch_from_source(Box::new(HungSource), registered("s1")).await;

        assert!(provider.current().is_none());
        assert!(started.elapsed() <= FETCH_DEADLINE + ATTEMPT_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn initial_fetch_does_not_retry_an_unimplemented_rpc() {
        let source = FakeSource::new([Err(Status::unimplemented("unknown method"))]);

        let (provider, _worker) = fetch_from_source(Box::new(source.clone()), registered("s1")).await;

        assert!(provider.current().is_none());
        assert!(provider.is_unsupported());
        assert_eq!(source.fetches(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn other_failures_do_not_mark_the_agent_unsupported() {
        for status in [
            Status::unavailable("down"),
            Status::internal("broken"),
            Status::deadline_exceeded("slow"),
        ] {
            let source = FakeSource::new([Err(status.clone())]);

            let (provider, _worker) = fetch_from_source(Box::new(source.clone()), registered("s1")).await;

            assert!(provider.current().is_none());
            assert!(!provider.is_unsupported(), "{status:?}");
            assert!(source.fetches() > 1, "{status:?} should be retried");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_success_after_a_registration_clears_unsupported() {
        let session_id = registered("s1");
        let source = FakeSource::new([Err(Status::unimplemented("unknown method"))]);
        let (provider, worker) = fetch_from_source(Box::new(source.clone()), session_id.clone()).await;
        assert!(provider.is_unsupported());
        let mut updates = provider.subscribe();
        updates.mark_unchanged();
        let supervisor = run_worker(worker).await;

        // The Datadog Agent was upgraded and restarted.
        source.push(Ok(env("host-a")));
        session_id.update(Some(SessionId::new("s2").unwrap()));
        updates.changed().await.unwrap();
        assert!(!provider.is_unsupported());
        assert_eq!(provider.current().unwrap().hostname(), Some("host-a"));

        supervisor.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_fetches_again_on_each_new_registration() {
        let session_id = registered("s1");
        let source = FakeSource::new([Ok(env("host-a"))]);
        let (provider, worker) = fetch_from_source(Box::new(source.clone()), session_id.clone()).await;
        let mut updates = provider.subscribe();
        updates.mark_unchanged();
        let supervisor = run_worker(worker).await;
        settle().await;
        assert_eq!(source.fetches(), 1);

        // A failed refresh clears the session, which isn't a registration.
        session_id.update(None);
        settle().await;
        assert_eq!(source.fetches(), 1);

        // The Datadog Agent restarted with a new hostname.
        source.push(Ok(env("host-b")));
        session_id.update(Some(SessionId::new("s2").unwrap()));
        updates.changed().await.unwrap();
        assert_eq!(provider.current().unwrap().hostname(), Some("host-b"));
        assert_eq!(source.fetches(), 2);

        supervisor.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_fetches_when_the_registration_changed_during_the_initial_fetch() {
        let session_id = registered("s1");
        let source = FakeSource::new([Ok(env("host-a"))]);
        let (provider, worker) = fetch_from_source(Box::new(source.clone()), session_id.clone()).await;

        // The registration changes before the worker runs.
        source.push(Ok(env("host-b")));
        session_id.update(Some(SessionId::new("s2").unwrap()));

        let mut updates = provider.subscribe();
        updates.mark_unchanged();
        let supervisor = run_worker(worker).await;
        updates.changed().await.unwrap();
        assert_eq!(provider.current().unwrap().hostname(), Some("host-b"));

        supervisor.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_retries_a_missing_cluster_id_until_it_arrives() {
        let source = FakeSource::new([Ok(kubernetes_env(None)), Ok(kubernetes_env(None))]);
        let (provider, worker) = fetch_from_source(Box::new(source.clone()), registered("s1")).await;
        let mut updates = provider.subscribe();
        updates.mark_unchanged();
        let supervisor = run_worker(worker).await;

        // The first retry finds no cluster ID yet, which doesn't notify subscribers.
        tokio::time::sleep(CLUSTER_ID_INITIAL_BACKOFF + Duration::from_secs(1)).await;
        assert_eq!(source.fetches(), 2);
        assert!(!updates.has_changed().unwrap());

        // The second retry finds it.
        source.push(Ok(kubernetes_env(Some("cluster-1"))));
        updates.changed().await.unwrap();
        assert_eq!(source.fetches(), 3);
        assert_eq!(provider.current().unwrap().cluster_id(), Some("cluster-1"));

        // With the cluster ID present, the worker stops asking.
        tokio::time::sleep(CLUSTER_ID_MAX_BACKOFF * 2).await;
        assert_eq!(source.fetches(), 3);

        supervisor.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_stops_retrying_a_missing_cluster_id_after_the_last_attempt() {
        let source = FakeSource::new([Ok(kubernetes_env(None))]);
        let (_provider, worker) = fetch_from_source(Box::new(source.clone()), registered("s1")).await;
        let supervisor = run_worker(worker).await;

        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
        assert_eq!(source.fetches(), 1 + CLUSTER_ID_MAX_ATTEMPTS as usize);

        supervisor.shutdown().await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_does_not_retry_a_cluster_id_outside_kubernetes() {
        let source = FakeSource::new([Ok(env("host-a"))]);
        let (_provider, worker) = fetch_from_source(Box::new(source.clone()), registered("s1")).await;
        let supervisor = run_worker(worker).await;

        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
        assert_eq!(source.fetches(), 1);

        supervisor.shutdown().await.unwrap();
    }
}
