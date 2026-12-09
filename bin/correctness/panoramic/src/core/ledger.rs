//! Tracks test resources for cleanup by the runner.

use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use airlock::container::Container;
use airlock::host::HostProcess;
use airlock::scope::CaseScope;
use futures::future::join_all;
use k8s_openapi::api::core::v1::Namespace;
use k8s_openapi::api::rbac::v1::{ClusterRole, ClusterRoleBinding};
use kube::api::{Api, DeleteParams};
use kube::Client;
use rand::RngExt as _;
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use tokio::time::{sleep, timeout_at, Instant};
use tokio_util::sync::CancellationToken;

use crate::core::result::{Issue, IssueKind, ReclaimEntry, ReclaimResult};

/// Shared budget for stopping a case's tracked tasks and removing its resources.
pub(crate) const RECLAIM_TIME: Duration = Duration::from_secs(30);

/// How long a stopped host process has to exit after SIGTERM before it is sent SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(2);

/// Kills every process of the node that runs a program from directory `$1`, waits until none is left, and removes the
/// directory. Nothing else stops such a process: it runs in the node, outside every namespace.
const REMOVE_NODE_DIRECTORY: &str = r#"
while :; do
    left=
    for proc in /proc/[0-9]*; do
        case "$(readlink "$proc/exe" 2>/dev/null)" in
            "$1"/*) kill -9 "${proc#/proc/}" 2>/dev/null && left=1 ;;
        esac
    done
    [ -z "$left" ] && break
    sleep 0.1
done
rm -rf "$1"
"#;

/// How often reclaim checks whether a deleted namespace is gone.
const NAMESPACE_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Returns a random lowercase alphanumeric ID suitable for Docker and Kubernetes names.
pub(crate) fn random_id() -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..8)
        .map(|_| ALPHABET[rng.random_range(0..ALPHABET.len())] as char)
        .collect()
}

/// Shares a case's registered resources between its test body and the runner.
///
/// Register case scopes and namespaces before creation requests. The runner calls
/// [`Self::reclaim`] to attempt removal in reverse registration order. Dropping the last ledger handle sends SIGKILL to
/// registered process groups; directories, Docker resources, and namespaces require explicit reclaim.
#[derive(Clone, Debug, Default)]
pub(crate) struct ResourceLedger {
    entries: Arc<Mutex<Vec<Entry>>>,
}

#[derive(Debug)]
struct Entry {
    resource: Resource,
    /// Whether a creation request for this resource was cut short.
    unsettled: bool,
}

/// A resource the runner knows how to remove.
enum Resource {
    /// The containers, volume and network of one case scope.
    CaseScope(CaseScope),
    /// A host program and its process group.
    HostProcess(HostProcess),
    /// A Kubernetes namespace, removed through the client that created it.
    Namespace { name: String, client: Client },
    /// A ClusterRole and the ClusterRoleBinding of the same name, removed through the client that created them. The
    /// case's namespace owns them, and the ledger deletes them itself so that reclaim does not wait for the garbage
    /// collector.
    ClusterRole { name: String, client: Client },
    /// A host directory whose removal depends on earlier results in the reclaim walk.
    Directory(PathBuf),
    /// A directory on a kind node, removed through the node's container once every namespace of the walk is gone, so a
    /// pod still running cannot lose the files it mounts. The processes the node runs from the directory, such as a
    /// courier following a pod's log file, are killed first.
    NodeDirectory { node: Container, path: String },
}

/// A namespace awaiting confirmation that deletion finished.
struct Terminating {
    api: Api<Namespace>,
    name: String,
}

/// A cleanup result with an optional explanation for failed or unconfirmed removal.
type Settled = (ReclaimResult, Option<String>);

/// How far one resource's removal got during the reclaim walk.
enum Removal {
    Settled(Settled),
    Terminating(Box<Terminating>),
    /// A resource removed after every namespace is confirmed gone.
    AfterNamespaces(Resource),
}

impl Resource {
    /// Removes the resource, returning a namespace that is still terminating.
    ///
    /// A directory or namespace that is already gone counts as removed. Filesystem removal may continue on a
    /// blocking thread after its future is dropped. A case scope's Docker requests are bounded by `deadline`.
    async fn remove(self, deadline: Instant) -> Result<Option<Terminating>, GenericError> {
        match self {
            Self::CaseScope(scope) => scope.reclaim(deadline).await.map(|()| None),
            Self::HostProcess(process) => process.stop(STOP_GRACE).await.map(|()| None),
            Self::Namespace { name, client } => {
                let api = Api::<Namespace>::all(client);
                match api.delete(&name, &DeleteParams::default()).await {
                    Ok(_) => Ok(Some(Terminating { api, name })),
                    Err(kube::Error::Api(status)) if status.is_not_found() => Ok(None),
                    Err(e) => Err(generic_error!("Failed to delete namespace '{}': {}", name, e)),
                }
            }
            Self::ClusterRole { name, client } => {
                let bindings = Api::<ClusterRoleBinding>::all(client.clone());
                let roles = Api::<ClusterRole>::all(client);
                for (kind, deleted) in [
                    (
                        "ClusterRoleBinding",
                        bindings.delete(&name, &DeleteParams::default()).await.map(|_| ()),
                    ),
                    (
                        "ClusterRole",
                        roles.delete(&name, &DeleteParams::default()).await.map(|_| ()),
                    ),
                ] {
                    match deleted {
                        Ok(()) => {}
                        Err(kube::Error::Api(status)) if status.is_not_found() => {}
                        Err(e) => return Err(generic_error!("Failed to delete {} '{}': {}", kind, name, e)),
                    }
                }
                Ok(None)
            }
            Self::Directory(path) => match tokio::fs::remove_dir_all(&path).await {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                removed => removed
                    .map(|()| None)
                    .with_error_context(|| format!("Failed to remove '{}'", path.display())),
            },
            Self::NodeDirectory { node, path } => {
                let argv = ["sh", "-c", REMOVE_NODE_DIRECTORY, "sh", &path]
                    .map(str::to_string)
                    .to_vec();
                let removed = node
                    .exec(argv, None, deadline)
                    .await
                    .with_error_context(|| format!("Failed to remove '{}' on node '{}'", path, node.name()))?;
                if removed.exit_code != 0 {
                    return Err(generic_error!(
                        "Failed to remove '{}' on node '{}': the removal exited with {}: {}",
                        path,
                        node.name(),
                        removed.exit_code,
                        String::from_utf8_lossy(&removed.stderr).trim()
                    ));
                }
                Ok(None)
            }
        }
    }
}

impl fmt::Debug for Resource {
    /// Omits the client of a namespace or ClusterRole, which isn't `Debug`, and names a case scope by its resource name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CaseScope(scope) => f.debug_tuple("CaseScope").field(&scope.resource_name()).finish(),
            Self::HostProcess(process) => f.debug_tuple("HostProcess").field(process).finish(),
            Self::Namespace { name, .. } => f.debug_struct("Namespace").field("name", name).finish_non_exhaustive(),
            Self::ClusterRole { name, .. } => f
                .debug_struct("ClusterRole")
                .field("name", name)
                .finish_non_exhaustive(),
            Self::Directory(path) => f.debug_tuple("Directory").field(path).finish(),
            Self::NodeDirectory { node, path } => f
                .debug_struct("NodeDirectory")
                .field("node", &node.name())
                .field("path", path)
                .finish(),
        }
    }
}

impl fmt::Display for Resource {
    /// Resource label used in cleanup reports.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CaseScope(scope) => write!(f, "case_scope:{}", scope.resource_name()),
            Self::HostProcess(process) => write!(f, "host_process:{}", process.name()),
            Self::Namespace { name, .. } => write!(f, "namespace:{}", name),
            Self::ClusterRole { name, .. } => write!(f, "cluster_role:{}", name),
            Self::Directory(path) => write!(f, "directory:{}", path.display()),
            Self::NodeDirectory { path, .. } => write!(f, "node_directory:{}", path),
        }
    }
}

impl Terminating {
    /// Polls until the namespace is gone.
    async fn gone(self) -> Result<(), GenericError> {
        loop {
            match self.api.get_opt(&self.name).await {
                Ok(None) => return Ok(()),
                Ok(Some(_)) => sleep(NAMESPACE_POLL_INTERVAL).await,
                Err(e) => {
                    return Err(generic_error!(
                        "Failed to check whether namespace '{}' is gone: {}",
                        self.name,
                        e
                    ))
                }
            }
        }
    }
}

/// Why a resource is kept when `kept_by` was not reclaimed.
fn kept(kept_by: &str) -> Option<String> {
    Some(format!("kept because {} was not reclaimed", kept_by))
}

/// Removes `resource` during the reclaim walk. A directory is kept when `kept_by`, an earlier removal of the walk,
/// failed or is unconfirmed, and a node directory waits for every namespace.
async fn walk_step(resource: Resource, unsettled: bool, kept_by: Option<&str>, deadline: Instant) -> Removal {
    match (&resource, kept_by) {
        (Resource::Directory(_) | Resource::NodeDirectory { .. }, Some(kept_by)) => {
            Removal::Settled((ReclaimResult::Leaked, kept(kept_by)))
        }
        (Resource::NodeDirectory { .. }, None) => Removal::AfterNamespaces(resource),
        _ => match timeout_at(deadline, resource.remove(deadline)).await {
            Ok(Ok(Some(terminating))) => Removal::Terminating(Box::new(terminating)),
            Ok(Ok(None)) => Removal::Settled(removed(unsettled)),
            Ok(Err(e)) => Removal::Settled((ReclaimResult::Leaked, Some(format!("{:#}", e)))),
            Err(_) => Removal::Settled((
                ReclaimResult::Unsettled,
                Some(format!(
                    "still being removed when the {:?} reclaim budget expired",
                    RECLAIM_TIME
                )),
            )),
        },
    }
}

/// Keeps a completed removal unsettled when creation may still finish afterward.
fn removed(unsettled: bool) -> Settled {
    if unsettled {
        (
            ReclaimResult::Unsettled,
            Some("a creation request was cut short, so something created after removal may remain".to_string()),
        )
    } else {
        (ReclaimResult::Reclaimed, None)
    }
}

impl ResourceLedger {
    fn lock(&self) -> MutexGuard<'_, Vec<Entry>> {
        // Every update is a single push or flag write, so the entries stay consistent if a holder panics.
        self.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn register(&self, resource: Resource) {
        self.lock().push(Entry {
            resource,
            unsettled: false,
        });
    }

    /// Registers a case scope. Call it before preparing the scope.
    pub(crate) fn case_scope(&self, scope: CaseScope) {
        self.register(Resource::CaseScope(scope));
    }

    /// Takes ownership of a started host program. Call it as soon as the program starts.
    pub(crate) fn host_process(&self, process: HostProcess) {
        self.register(Resource::HostProcess(process));
    }

    /// Registers a namespace, which reclaim deletes through `client`. Call it before creating the namespace.
    pub(crate) fn namespace(&self, client: Client, name: String) {
        self.register(Resource::Namespace { name, client });
    }

    /// Registers a ClusterRole and the ClusterRoleBinding of the same name, which reclaim deletes through `client`.
    /// Call it before creating either.
    pub(crate) fn cluster_role(&self, client: Client, name: String) {
        self.register(Resource::ClusterRole { name, client });
    }

    /// Registers a directory the case created. Call it before creating the directory.
    pub(crate) fn directory(&self, path: PathBuf) {
        self.register(Resource::Directory(path));
    }

    /// Registers a directory the case creates on the kind node `node`. Call it before creating the directory, and
    /// before registering the namespaces whose pods mount it.
    pub(crate) fn node_directory(&self, node: Container, path: String) {
        self.register(Resource::NodeDirectory { node, path });
    }

    /// The labels of the registered resources, as reclaim reports them, in registration order.
    #[cfg(test)]
    pub(crate) fn labels(&self) -> Vec<String> {
        self.lock().iter().map(|entry| entry.resource.to_string()).collect()
    }

    /// Marks a creation request cut short: the runtime may finish creating the resource after removal.
    fn mark_unsettled(&self, name: &str) {
        for entry in self.lock().iter_mut() {
            let named = match &entry.resource {
                Resource::CaseScope(scope) => scope.resource_name() == name,
                Resource::Namespace { name: namespace, .. } | Resource::ClusterRole { name: namespace, .. } => {
                    namespace == name
                }
                Resource::NodeDirectory { path, .. } => path == name,
                Resource::HostProcess(_) | Resource::Directory(_) => false,
            };
            if named {
                entry.unsettled = true;
            }
        }
    }

    /// Runs a creation request for the registered case scope, namespace, ClusterRole or node directory `name`. A
    /// case scope's name is its resource name, and a node directory's is its path. A write into a node directory counts
    /// as creating it.
    ///
    /// If cancellation drops the request, returns `None` and marks the resource unsettled.
    pub(crate) async fn create<F>(&self, name: &str, cancel: &CancellationToken, request: F) -> Option<F::Output>
    where
        F: Future,
    {
        let created = cancel.run_until_cancelled(request).await;
        if created.is_none() {
            self.mark_unsettled(name);
        }
        created
    }

    /// Runs a creation request bounded by `deadline` as [`Self::create`] does. A request that fails once `deadline` has
    /// passed was cut short too, so it also marks the resource unsettled.
    pub(crate) async fn create_by<F, T>(
        &self, name: &str, cancel: &CancellationToken, deadline: Instant, request: F,
    ) -> Option<Result<T, GenericError>>
    where
        F: Future<Output = Result<T, GenericError>>,
    {
        let created = self.create(name, cancel, request).await;
        if matches!(created, Some(Err(_))) && Instant::now() >= deadline {
            self.mark_unsettled(name);
        }
        created
    }

    /// Attempts cleanup in reverse registration order under one deadline.
    ///
    /// Host processes that are next to each other in the walk stop at the same time, so their grace periods overlap.
    /// Namespace deletions start during the walk; confirmation polls run concurrently afterward, and a node directory
    /// is removed once every namespace is confirmed gone. Returns results in reverse registration order and an issue
    /// for each failed or unconfirmed removal. Expiry drops pending removal
    /// futures; dropping a process sends SIGKILL if needed.
    pub(crate) async fn reclaim(&self, deadline: Instant) -> (Vec<ReclaimEntry>, Vec<Issue>) {
        let entries = std::mem::take(&mut *self.lock());
        let mut removals = Vec::with_capacity(entries.len());
        // Preserve directories that a failed or unconfirmed removal may still need. Pending namespace deletions use
        // kind-node paths and can finish independently of these host directories.
        let mut kept_by: Option<String> = None;

        let host_process = |entry: &Entry| matches!(entry.resource, Resource::HostProcess(_));
        let mut walk = entries.into_iter().rev().peekable();
        while let Some(entry) = walk.next() {
            let mut step = vec![entry];
            if host_process(&step[0]) {
                step.extend(std::iter::from_fn(|| walk.next_if(host_process)));
            }
            let kept_by_now = kept_by.as_deref();
            let removed = join_all(step.into_iter().map(|Entry { resource, unsettled }| async move {
                let label = resource.to_string();
                let namespace = matches!(resource, Resource::Namespace { .. });
                let removal = walk_step(resource, unsettled, kept_by_now, deadline).await;
                (label, unsettled, namespace, removal)
            }))
            .await;
            for (label, unsettled, namespace, removal) in removed {
                if let Removal::Settled((_, Some(_))) = removal {
                    kept_by.get_or_insert_with(|| label.clone());
                }
                removals.push((label, unsettled, namespace, removal));
            }
        }

        let confirmed = join_all(
            removals
                .into_iter()
                .map(|(label, unsettled, namespace, removal)| async move {
                    let settled = match removal {
                        Removal::Settled(settled) => Ok(settled),
                        Removal::Terminating(terminating) => Ok(match timeout_at(deadline, terminating.gone()).await {
                            Ok(Ok(())) => removed(unsettled),
                            Ok(Err(e)) => (ReclaimResult::Leaked, Some(format!("{:#}", e))),
                            Err(_) => (
                                ReclaimResult::Unsettled,
                                Some(format!(
                                    "still terminating when the {:?} reclaim budget expired",
                                    RECLAIM_TIME
                                )),
                            ),
                        }),
                        Removal::AfterNamespaces(resource) => Err(resource),
                    };
                    (label, unsettled, namespace, settled)
                }),
        )
        .await;

        // A pod of a namespace that is not gone may still use the node directory.
        let namespace_kept = confirmed
            .iter()
            .find_map(|(label, _, namespace, settled)| match settled {
                Ok((result, _)) if *namespace && *result != ReclaimResult::Reclaimed => Some(label.clone()),
                _ => None,
            });
        let mut settled = Vec::with_capacity(confirmed.len());
        for (label, unsettled, _, outcome) in confirmed {
            let outcome = match (outcome, &namespace_kept) {
                (Ok(settled), _) => settled,
                (Err(_), Some(kept_by)) => (ReclaimResult::Leaked, kept(kept_by)),
                (Err(resource), None) => match timeout_at(deadline, resource.remove(deadline)).await {
                    Ok(Ok(_)) => removed(unsettled),
                    Ok(Err(e)) => (ReclaimResult::Leaked, Some(format!("{:#}", e))),
                    Err(_) => (
                        ReclaimResult::Unsettled,
                        Some(format!(
                            "still being removed when the {:?} reclaim budget expired",
                            RECLAIM_TIME
                        )),
                    ),
                },
            };
            settled.push((label, outcome));
        }

        let mut reclaim = Vec::with_capacity(settled.len());
        let mut issues = Vec::new();
        for (label, (result, detail)) in settled {
            if let Some(detail) = detail {
                let kind = match result {
                    ReclaimResult::Unsettled => IssueKind::ResourceUnsettled,
                    _ => IssueKind::ResourceLeaked,
                };
                issues.push(Issue {
                    kind,
                    message: format!("{}: {}", label, detail),
                });
            }
            reclaim.push(ReclaimEntry {
                resource: label,
                result,
            });
        }

        (reclaim, issues)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::task::Poll;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::core::tasks::{CaseTasks, TASK_STOP_TIME};

    /// Bounds every reclaim in these tests.
    const BOUND: Duration = Duration::from_secs(10);

    /// Reclaim budget allowing several namespace polls.
    const BUDGET: Duration = Duration::from_secs(5);

    /// Short reclaim budget for namespaces that never disappear.
    const SHORT_BUDGET: Duration = Duration::from_secs(1);

    const NAMESPACE: &str = "airlock-ab12cd34-baseline";

    /// A fake Kubernetes API with canned responses and recorded requests.
    struct FakeApi {
        client: Client,
        /// Each request's method and path.
        requests: Arc<Mutex<Vec<String>>>,
        server: JoinHandle<()>,
    }

    /// Maps the method, path, and prior matching request count to an HTTP status and JSON body.
    type Respond = fn(&str, &str, usize) -> (u16, String);

    impl FakeApi {
        async fn start(respond: Respond) -> Self {
            let _ = crate::default_crypto_provider().install_default();
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("the fake API should bind");
            let address = listener.local_addr().expect("the listener should have an address");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = requests.clone();
            let server = tokio::spawn(async move {
                let mut seen = HashMap::<String, usize>::new();
                loop {
                    let (mut stream, _) = listener.accept().await.expect("the fake API should accept");
                    let mut request = Vec::new();
                    let mut buf = [0; 1024];
                    let head_end = loop {
                        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                            break end + 4;
                        }
                        let read = stream.read(&mut buf).await.expect("the request should be readable");
                        if read == 0 {
                            break request.len();
                        }
                        request.extend_from_slice(&buf[..read]);
                    };
                    let head = String::from_utf8_lossy(&request[..head_end]).into_owned();
                    // Drain the body so connection closure preserves the response for the client.
                    let body_len = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    while request.len() < head_end + body_len {
                        let read = stream.read(&mut buf).await.expect("the body should be readable");
                        if read == 0 {
                            break;
                        }
                        request.extend_from_slice(&buf[..read]);
                    }
                    let mut request_line = head.lines().next().unwrap_or_default().split(' ');
                    let method = request_line.next().unwrap_or_default();
                    let path = request_line.next().unwrap_or_default();
                    let path = path.split('?').next().unwrap_or_default();
                    let key = format!("{} {}", method, path);
                    let count = seen.entry(key.clone()).or_default();
                    let (status, body) = respond(method, path, *count);
                    *count += 1;
                    recorded.lock().unwrap().push(key);
                    let response = format!(
                        "HTTP/1.1 {} Fake\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{}",
                        status,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
            let config = kube::Config::new(
                format!("http://{}", address)
                    .parse()
                    .expect("the fake API's address should be a URI"),
            );
            let client = Client::try_from(config).expect("kube should build a client for the fake API");
            Self {
                client,
                requests,
                server,
            }
        }

        /// Registers `names` in a new ledger through the fake's client.
        fn ledger(&self, names: &[&str]) -> ResourceLedger {
            let ledger = ResourceLedger::default();
            for name in names {
                ledger.namespace(self.client.clone(), name.to_string());
            }
            ledger
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for FakeApi {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    /// A namespace in `phase`, named by the last segment of `path`.
    fn namespace_json(path: &str, phase: &str) -> String {
        let name = path.rsplit('/').next().unwrap_or_default();
        format!(
            r#"{{"apiVersion":"v1","kind":"Namespace","metadata":{{"name":"{}"}},"status":{{"phase":"{}"}}}}"#,
            name, phase
        )
    }

    fn status_json(code: u16, reason: &str, message: &str) -> String {
        format!(
            r#"{{"apiVersion":"v1","kind":"Status","metadata":{{}},"status":"Failure","message":"{}","reason":"{}","code":{}}}"#,
            message, reason, code
        )
    }

    fn not_found(path: &str) -> (u16, String) {
        (404, status_json(404, "NotFound", &format!("{} not found", path)))
    }

    /// Accepts every deletion and reports every namespace as terminating.
    fn always_terminating(method: &str, path: &str, _: usize) -> (u16, String) {
        match method {
            "DELETE" | "GET" => (200, namespace_json(path, "Terminating")),
            _ => (500, status_json(500, "InternalError", "unexpected request")),
        }
    }

    async fn reclaim(ledger: &ResourceLedger, budget: Duration) -> (Vec<ReclaimEntry>, Vec<Issue>) {
        tokio::time::timeout(BOUND, ledger.reclaim(Instant::now() + budget))
            .await
            .expect("reclaim should finish within the bound")
    }

    fn entry(resource: &str, result: ReclaimResult) -> ReclaimEntry {
        ReclaimEntry {
            resource: resource.to_string(),
            result,
        }
    }

    #[test]
    fn directory_removal_yields_to_the_reclaim_deadline() {
        // Synchronous removal in Resource::remove prevented the reclaim timer from running. Occupy the blocking
        // pool so async removal must wait, then expire the budget before any filesystem work can start.
        let parent = tempfile::tempdir().expect("temp dir should be creatable");
        let directory = parent.path().join("state");
        std::fs::create_dir(&directory).expect("the state directory should be creatable");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .expect("the runtime should build");

        runtime.block_on(async {
            let (release, wait) = std::sync::mpsc::channel::<()>();
            let (started, ready) = tokio::sync::oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
            });
            ready.await.expect("the blocking task should start");

            let ledger = ResourceLedger::default();
            ledger.directory(directory.clone());
            let reclaim = ledger.reclaim(Instant::now() + RECLAIM_TIME);
            tokio::pin!(reclaim);
            std::future::poll_fn(|cx| {
                assert!(reclaim.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            tokio::time::advance(RECLAIM_TIME).await;
            let (reclaim, issues) = reclaim.await;

            assert_eq!(
                reclaim,
                [ReclaimEntry {
                    resource: format!("directory:{}", directory.display()),
                    result: ReclaimResult::Unsettled,
                }]
            );
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].kind, IssueKind::ResourceUnsettled);
            assert!(issues[0].message.contains("reclaim budget expired"), "{:?}", issues[0]);
            assert!(directory.exists(), "removal should still be queued");
            drop(release);
            blocker.await.expect("the blocking task should finish");
        });
    }

    #[tokio::test]
    async fn a_directory_with_nested_files_is_reclaimed() {
        let parent = tempfile::tempdir().expect("temp dir should be creatable");
        let directory = parent.path().join("state");
        std::fs::create_dir_all(directory.join("nested")).expect("the nested directory should be creatable");
        std::fs::write(directory.join("nested/file"), b"state").expect("the nested file should be writable");
        let ledger = ResourceLedger::default();
        ledger.directory(directory.clone());

        let (reclaim, issues) = ledger.reclaim(Instant::now() + RECLAIM_TIME).await;

        assert_eq!(
            reclaim,
            [ReclaimEntry {
                resource: format!("directory:{}", directory.display()),
                result: ReclaimResult::Reclaimed,
            }]
        );
        assert_eq!(issues, []);
        assert!(!directory.exists());
        assert!(parent.path().exists());
    }

    #[tokio::test]
    async fn a_directory_that_is_already_gone_counts_as_reclaimed() {
        let parent = tempfile::tempdir().expect("temp dir should be creatable");
        let missing = parent.path().join("missing");
        let ledger = ResourceLedger::default();
        ledger.directory(missing.clone());

        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

        assert_eq!(
            reclaim,
            [entry(
                &format!("directory:{}", missing.display()),
                ReclaimResult::Reclaimed
            )]
        );
        assert_eq!(issues, []);
    }

    /// Starts `name` in `dir` as a host process that ignores SIGTERM, and returns once it does.
    #[cfg(unix)]
    async fn ignoring_sigterm(name: &str, dir: &std::path::Path) -> HostProcess {
        use airlock::container::Output;
        use airlock::host::HostCommand;
        use futures::StreamExt as _;

        let command = HostCommand {
            name: name.to_string(),
            program: PathBuf::from("/bin/sh"),
            args: ["-c", "trap '' TERM; echo ready; exec sleep 60"]
                .map(str::to_string)
                .to_vec(),
            env: Default::default(),
            dir: dir.to_path_buf(),
            stdin: None,
        };
        let (process, mut output, _) = HostProcess::spawn(command).expect("sh should start");
        loop {
            let chunk = tokio::time::timeout(BOUND, output.next())
                .await
                .expect("sh should write within the bound");
            match chunk {
                Some(Ok(Output::Stdout(bytes))) if bytes.starts_with(b"ready") => return process,
                Some(Ok(_)) => {}
                Some(Err(e)) => panic!("the output of {} should be readable: {:#}", name, e),
                None => panic!("{} should write `ready` before it closes its output", name),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn host_processes_next_to_each_other_stop_at_the_same_time() {
        let parent = tempfile::tempdir().expect("temp dir should be creatable");
        let directory = parent.path().join("state");
        std::fs::create_dir(&directory).expect("the state directory should be creatable");
        let ledger = ResourceLedger::default();
        ledger.directory(directory.clone());
        for name in ["first", "second"] {
            ledger.host_process(ignoring_sigterm(name, &directory).await);
        }

        let started = Instant::now();
        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;
        let took = started.elapsed();

        assert_eq!(
            reclaim,
            [
                entry("host_process:second", ReclaimResult::Reclaimed),
                entry("host_process:first", ReclaimResult::Reclaimed),
                entry(&format!("directory:{}", directory.display()), ReclaimResult::Reclaimed),
            ]
        );
        assert_eq!(issues, []);
        assert!(!directory.exists());
        // Each process waits out the whole grace, and the two graces overlap.
        assert!(
            took >= STOP_GRACE && took < 2 * STOP_GRACE,
            "reclaim took {:?}, and one grace is {:?}",
            took,
            STOP_GRACE
        );
    }

    #[tokio::test]
    async fn a_namespace_is_reclaimed_once_it_is_gone() {
        let api = FakeApi::start(|method, path, seen| match (method, seen) {
            ("DELETE", _) => (200, namespace_json(path, "Terminating")),
            ("GET", 0) => (200, namespace_json(path, "Terminating")),
            ("GET", _) => not_found(path),
            _ => (500, status_json(500, "InternalError", "unexpected request")),
        })
        .await;
        let ledger = api.ledger(&[NAMESPACE]);

        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

        assert_eq!(
            reclaim,
            [entry(&format!("namespace:{}", NAMESPACE), ReclaimResult::Reclaimed)]
        );
        assert_eq!(issues, []);
        let path = format!("/api/v1/namespaces/{}", NAMESPACE);
        assert_eq!(
            api.requests(),
            [
                format!("DELETE {}", path),
                format!("GET {}", path),
                format!("GET {}", path)
            ]
        );
    }

    #[tokio::test]
    async fn a_namespace_still_terminating_at_the_deadline_is_unsettled() {
        let api = FakeApi::start(always_terminating).await;
        let ledger = api.ledger(&[NAMESPACE]);

        let (reclaim, issues) = reclaim(&ledger, SHORT_BUDGET).await;

        let resource = format!("namespace:{}", NAMESPACE);
        assert_eq!(reclaim, [entry(&resource, ReclaimResult::Unsettled)]);
        assert_eq!(
            issues,
            [Issue {
                kind: IssueKind::ResourceUnsettled,
                message: format!(
                    "{}: still terminating when the {:?} reclaim budget expired",
                    resource, RECLAIM_TIME
                ),
            }]
        );
    }

    #[tokio::test]
    async fn a_namespace_that_is_already_gone_counts_as_reclaimed() {
        let api = FakeApi::start(|method, path, _| match method {
            "DELETE" => not_found(path),
            _ => (500, status_json(500, "InternalError", "unexpected request")),
        })
        .await;
        let ledger = api.ledger(&[NAMESPACE]);

        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

        assert_eq!(
            reclaim,
            [entry(&format!("namespace:{}", NAMESPACE), ReclaimResult::Reclaimed)]
        );
        assert_eq!(issues, []);
    }

    #[tokio::test]
    async fn a_failed_namespace_delete_is_leaked() {
        let api = FakeApi::start(|_, _, _| (500, status_json(500, "InternalError", "boom"))).await;
        let ledger = api.ledger(&[NAMESPACE]);

        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

        assert_eq!(
            reclaim,
            [entry(&format!("namespace:{}", NAMESPACE), ReclaimResult::Leaked)]
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].kind, IssueKind::ResourceLeaked);
        assert!(
            issues[0].message.starts_with(&format!(
                "namespace:{}: Failed to delete namespace '{}': ",
                NAMESPACE, NAMESPACE
            )) && issues[0].message.contains("boom"),
            "{}",
            issues[0].message
        );
        assert_eq!(api.requests(), [format!("DELETE /api/v1/namespaces/{}", NAMESPACE)]);
    }

    const CLUSTER_ROLE: &str = "airlock-case-ab12cd34-kubelet";

    /// The object that a successful DELETE of `path`, a ClusterRole or a ClusterRoleBinding, returns.
    fn deleted_json(path: &str) -> String {
        let name = path.rsplit('/').next().unwrap_or_default();
        let (kind, extra) = if path.contains("/clusterrolebindings/") {
            (
                "ClusterRoleBinding",
                r#","roleRef":{"apiGroup":"rbac.authorization.k8s.io","kind":"ClusterRole","name":"r"}"#,
            )
        } else {
            ("ClusterRole", "")
        };
        format!(
            r#"{{"apiVersion":"rbac.authorization.k8s.io/v1","kind":"{}","metadata":{{"name":"{}"}}{}}}"#,
            kind, name, extra
        )
    }

    /// A ledger that holds the ClusterRole and ClusterRoleBinding `CLUSTER_ROLE`, through the fake's client.
    fn cluster_role_ledger(api: &FakeApi) -> ResourceLedger {
        let ledger = ResourceLedger::default();
        ledger.cluster_role(api.client.clone(), CLUSTER_ROLE.to_string());
        ledger
    }

    fn cluster_role_requests() -> [String; 2] {
        [
            format!(
                "DELETE /apis/rbac.authorization.k8s.io/v1/clusterrolebindings/{}",
                CLUSTER_ROLE
            ),
            format!(
                "DELETE /apis/rbac.authorization.k8s.io/v1/clusterroles/{}",
                CLUSTER_ROLE
            ),
        ]
    }

    #[tokio::test]
    async fn a_cluster_role_and_its_binding_are_deleted() {
        let api = FakeApi::start(|method, path, _| match method {
            "DELETE" => (200, deleted_json(path)),
            _ => (500, status_json(500, "InternalError", "unexpected request")),
        })
        .await;
        let ledger = cluster_role_ledger(&api);

        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

        assert_eq!(
            reclaim,
            [entry(
                &format!("cluster_role:{}", CLUSTER_ROLE),
                ReclaimResult::Reclaimed
            )]
        );
        assert_eq!(issues, []);
        assert_eq!(api.requests(), cluster_role_requests());
    }

    #[tokio::test]
    async fn a_cluster_role_that_is_already_gone_counts_as_reclaimed() {
        // The garbage collector may delete both objects first, once the namespace that owns them is gone.
        let api = FakeApi::start(|method, path, _| match method {
            "DELETE" => not_found(path),
            _ => (500, status_json(500, "InternalError", "unexpected request")),
        })
        .await;
        let ledger = cluster_role_ledger(&api);

        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

        assert_eq!(
            reclaim,
            [entry(
                &format!("cluster_role:{}", CLUSTER_ROLE),
                ReclaimResult::Reclaimed
            )]
        );
        assert_eq!(issues, []);
        assert_eq!(api.requests(), cluster_role_requests());
    }

    #[tokio::test]
    async fn a_failed_cluster_role_binding_delete_is_leaked() {
        let api = FakeApi::start(|_, _, _| (500, status_json(500, "InternalError", "boom"))).await;
        let ledger = cluster_role_ledger(&api);

        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

        assert_eq!(
            reclaim,
            [entry(&format!("cluster_role:{}", CLUSTER_ROLE), ReclaimResult::Leaked)]
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].kind, IssueKind::ResourceLeaked);
        assert!(
            issues[0].message.starts_with(&format!(
                "cluster_role:{}: Failed to delete ClusterRoleBinding '{}': ",
                CLUSTER_ROLE, CLUSTER_ROLE
            )) && issues[0].message.contains("boom"),
            "{}",
            issues[0].message
        );
    }

    #[tokio::test]
    async fn a_namespace_that_cannot_be_checked_is_leaked() {
        let api = FakeApi::start(|method, path, _| match method {
            "DELETE" => (200, namespace_json(path, "Terminating")),
            _ => (500, status_json(500, "InternalError", "boom")),
        })
        .await;
        let ledger = api.ledger(&[NAMESPACE]);

        let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

        assert_eq!(
            reclaim,
            [entry(&format!("namespace:{}", NAMESPACE), ReclaimResult::Leaked)]
        );
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].kind, IssueKind::ResourceLeaked);
        assert!(
            issues[0].message.starts_with(&format!(
                "namespace:{}: Failed to check whether namespace '{}' is gone: ",
                NAMESPACE, NAMESPACE
            )) && issues[0].message.contains("boom"),
            "{}",
            issues[0].message
        );
    }

    #[tokio::test]
    async fn every_namespace_is_deleted_before_any_wait() {
        let api = FakeApi::start(always_terminating).await;
        let names = [
            "airlock-ab12cd34-baseline",
            "airlock-ab12cd34-comparison",
            "airlock-ab12cd34-millstone",
        ];
        let ledger = api.ledger(&names);

        let (reclaim, _) = reclaim(&ledger, SHORT_BUDGET).await;

        let newest_first: Vec<_> = names.iter().rev().collect();
        assert_eq!(
            reclaim,
            newest_first
                .iter()
                .map(|name| entry(&format!("namespace:{}", name), ReclaimResult::Unsettled))
                .collect::<Vec<_>>()
        );
        let requests = api.requests();
        assert_eq!(
            requests[..3],
            newest_first
                .iter()
                .map(|name| format!("DELETE /api/v1/namespaces/{}", name))
                .collect::<Vec<_>>()
        );
        assert!(
            requests[3..].iter().all(|request| request.starts_with("GET ")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_creation_cut_short_by_the_task_stop_is_unsettled() {
        // Even confirmed deletion cannot rule out an interrupted creation finishing later.
        let never_created: Respond = |_, path, _| not_found(path);
        let deleted: Respond = |method, path, _| match method {
            "DELETE" => (200, namespace_json(path, "Terminating")),
            _ => not_found(path),
        };
        for respond in [never_created, deleted] {
            let api = FakeApi::start(respond).await;
            let ledger = api.ledger(&[NAMESPACE]);
            let tasks = CaseTasks::new(&CancellationToken::new());
            let entered = Arc::new(Notify::new());
            let (task_ledger, task_entered, stop) = (ledger.clone(), entered.clone(), tasks.stop.clone());
            tasks.spawn(async move {
                let request = async {
                    task_entered.notify_one();
                    std::future::pending::<()>().await
                };
                task_ledger.create(NAMESPACE, &stop, request).await
            });
            tokio::time::timeout(BOUND, entered.notified())
                .await
                .expect("the creation should start within the bound");

            let running = tasks.stop_all(Instant::now() + TASK_STOP_TIME).await;
            let (reclaim, issues) = reclaim(&ledger, BUDGET).await;

            assert_eq!(running, 0);
            let resource = format!("namespace:{}", NAMESPACE);
            assert_eq!(
                reclaim,
                [entry(&resource, ReclaimResult::Unsettled)],
                "{:?}",
                api.requests()
            );
            assert_eq!(
                issues,
                [Issue {
                    kind: IssueKind::ResourceUnsettled,
                    message: format!(
                        "{}: a creation request was cut short, so something created after removal may remain",
                        resource
                    ),
                }]
            );
        }
    }
}
