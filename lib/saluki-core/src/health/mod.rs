//! Health registry for tracking component readiness and liveness.

use std::future::Future;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::Duration,
};

use futures::StreamExt as _;
use saluki_error::{generic_error, GenericError};
use saluki_metrics::{static_metrics, Gauge, Histogram};
use tokio::{pin, time::Instant};
use tokio::{
    select,
    sync::{
        mpsc::{self, error::TrySendError},
        Notify,
    },
};
use tokio_util::time::{delay_queue::Key, DelayQueue};
use tracing::{debug, info, trace};

use crate::support::SubsystemIdentifier;

mod api;
pub use self::api::HealthAPIHandler;

mod worker;
pub use self::worker::HealthRegistryWorker;

const DEFAULT_PROBE_TIMEOUT_DUR: Duration = Duration::from_secs(5);
const DEFAULT_PROBE_BACKOFF_DUR: Duration = Duration::from_secs(1);

/// A handle for updating the health of a component.
pub struct Health {
    shared: Arc<SharedComponentState>,
    liveness: Option<LivenessChannel>,
    readiness_notify: Arc<Notify>,
}

impl Health {
    /// Marks the component as ready.
    pub fn mark_ready(&mut self) {
        self.update_readiness(true);
    }

    /// Marks the component as not ready.
    pub fn mark_not_ready(&mut self) {
        self.update_readiness(false);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "`all_ready` creates `Notified` before it checks readiness, so it can't miss a change"
    )]
    fn update_readiness(&self, ready: bool) {
        self.shared.ready.store(ready, Relaxed);
        self.shared.telemetry.update_readiness(ready);

        // Wake any tasks waiting in `HealthRegistry::all_ready` so they can re-check whether all components are ready.
        if ready {
            self.readiness_notify.notify_waiters();
        }
    }

    /// Waits for a liveness probe to be sent to the component, and then responds to it.
    ///
    /// This should generally be polled as part of a `select!` block to ensure it's checked alongside other
    /// asynchronous operations.
    ///
    /// For a component that runs in a topology, this method never resolves, because the topology answers liveness
    /// probes around the run future of the component.
    pub async fn live(&mut self) {
        match self.liveness.as_mut() {
            Some(channel) => {
                channel.respond().await;
            }
            None => std::future::pending().await,
        }
    }

    /// Takes the liveness responder out of this handle.
    ///
    /// After this call, the returned [`LivenessResponder`] answers the liveness probes for the component, and
    /// [`live`][Self::live] never resolves. The handle still controls readiness.
    ///
    /// Returns `None` if the responder was already taken.
    pub(crate) fn take_liveness_responder(&mut self) -> Option<LivenessResponder> {
        self.liveness.take().map(|channel| LivenessResponder { channel })
    }
}

/// The channel pair that carries liveness probes to a component and its responses back to the registry.
struct LivenessChannel {
    request_rx: mpsc::Receiver<LivenessRequest>,
    response_tx: mpsc::Sender<LivenessResponse>,
}

impl LivenessChannel {
    /// Waits for a liveness probe and responds to it.
    ///
    /// Returns `false` if the registry closed the probe channel, and `true` otherwise.
    async fn respond(&mut self) -> bool {
        match self.request_rx.recv().await {
            Some(request) => {
                let response = request.into_response();
                let _ = self.response_tx.send(response).await;
                true
            }
            None => false,
        }
    }
}

/// Answers liveness probes for a component while it runs a future.
///
/// A component that waits on an `.await` outside its `select!` loop can't answer probes. One example is a send into a
/// full downstream channel. The component is not stuck. It waits for backpressure to clear, but the registry marks it
/// as not live. `LivenessResponder` moves probe handling out of the component: [`drive`][Self::drive] answers probes
/// whenever the task of the component runs, whatever the component is waiting on.
///
/// The component is live while its task is scheduled and polled. A probe still fails if the task blocks the thread, or
/// if the runtime can't poll the task within the probe timeout.
///
/// # Missing
///
/// - Detection of a run future that waits forever. Such a component stays live, because its task still gets polled.
///   Examples are two components that each wait on a full channel that the other one drains, and a forwarder that
///   waits on a request that never completes. Catching these cases needs a progress-based signal, such as a check that
///   a component with buffered input still sends events.
pub(crate) struct LivenessResponder {
    channel: LivenessChannel,
}

impl LivenessResponder {
    /// Runs `fut` to completion and answers liveness probes while it runs.
    ///
    /// The probes and `fut` run in the same task. When `fut` completes, the responder is dropped, and the registry
    /// marks the component as dead at the next probe.
    pub(crate) async fn drive<F: Future>(mut self, fut: F) -> F::Output {
        pin!(fut);

        loop {
            select! {
                // Check probes first, so that each time the task wakes, a waiting probe is seen, even when `fut` uses
                // up the cooperative budget of the task.
                biased;

                open = self.channel.respond() => {
                    if !open {
                        // The registry is gone, so there are no more probes to answer.
                        return fut.await;
                    }
                },
                output = &mut fut => return output,
            }
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum HealthState {
    Live,
    Unknown,
    Dead,
}

#[static_metrics(prefix = health, labels(component_id))]
#[derive(Clone)]
struct Telemetry {
    component_ready: Gauge,
    component_live: Gauge,
    #[metric(level = trace)]
    component_liveness_latency_seconds: Histogram,
}

impl Telemetry {
    fn from_name(name: &SubsystemIdentifier) -> Self {
        Self::new(name)
    }

    fn update_readiness(&self, ready: bool) {
        self.component_ready().set(if ready { 1.0 } else { 0.0 });
    }

    fn update_liveness(&self, state: HealthState, response_latency: Duration) {
        let live = match state {
            HealthState::Live => 1.0,
            HealthState::Unknown => 0.0,
            HealthState::Dead => -1.0,
        };

        self.component_live().set(live);
        self.component_liveness_latency_seconds()
            .record(response_latency.as_secs_f64());
    }
}

struct SharedComponentState {
    ready: AtomicBool,
    telemetry: Telemetry,
}

struct ComponentState {
    name: SubsystemIdentifier,
    health: HealthState,
    shared: Arc<SharedComponentState>,
    request_tx: mpsc::Sender<LivenessRequest>,
    last_response: Instant,
    last_response_latency: Duration,
}

impl ComponentState {
    fn new(
        name: SubsystemIdentifier, response_tx: mpsc::Sender<LivenessResponse>, readiness_notify: Arc<Notify>,
    ) -> (Self, Health) {
        let shared = Arc::new(SharedComponentState {
            ready: AtomicBool::new(false),
            telemetry: Telemetry::from_name(&name),
        });
        let (request_tx, request_rx) = mpsc::channel(1);

        let state = Self {
            name,
            health: HealthState::Unknown,
            shared: Arc::clone(&shared),
            request_tx,
            last_response: Instant::now(),
            last_response_latency: Duration::from_secs(0),
        };

        let handle = Health {
            shared,
            liveness: Some(LivenessChannel {
                request_rx,
                response_tx,
            }),
            readiness_notify,
        };

        (state, handle)
    }

    fn is_ready(&self) -> bool {
        // We consider a component ready if it's marked as ready (duh) and it's not dead.
        //
        // Being "dead" is a special case as it means the component is very likely not even running at all, not just
        // responding slowly or deadlocked. In these cases, it can't possibly be ready since it's not even running.
        self.shared.ready.load(Relaxed) && self.health != HealthState::Dead
    }

    fn is_live(&self) -> bool {
        self.health == HealthState::Live
    }

    fn mark_live(&mut self, response_sent: Instant, response_latency: Duration) {
        self.health = HealthState::Live;
        self.last_response = response_sent;
        self.last_response_latency = response_latency;
        self.shared.telemetry.update_liveness(self.health, response_latency);
    }

    fn mark_not_live(&mut self) {
        self.health = HealthState::Unknown;

        // We use the default timeout as the latency for when the component is not considered alive.
        self.shared
            .telemetry
            .update_liveness(self.health, DEFAULT_PROBE_TIMEOUT_DUR);
    }

    fn mark_dead(&mut self) {
        self.health = HealthState::Dead;

        // We use the default timeout as the latency for when the component is not considered alive.
        self.shared
            .telemetry
            .update_liveness(self.health, DEFAULT_PROBE_TIMEOUT_DUR);
    }
}

struct LivenessRequest {
    component_id: usize,
    timeout_key: Key,
    request_sent: Instant,
}

impl LivenessRequest {
    fn new(component_id: usize, timeout_key: Key) -> Self {
        Self {
            component_id,
            timeout_key,
            request_sent: Instant::now(),
        }
    }

    fn into_response(self) -> LivenessResponse {
        LivenessResponse {
            request: self,
            response_sent: Instant::now(),
        }
    }
}

struct LivenessResponse {
    request: LivenessRequest,
    response_sent: Instant,
}

enum HealthUpdate {
    Alive {
        last_response: Instant,
        last_response_latency: Duration,
    },
    Unknown,
    Dead,
}

impl HealthUpdate {
    fn as_str(&self) -> &'static str {
        match self {
            HealthUpdate::Alive { .. } => "alive",
            HealthUpdate::Unknown => "unknown",
            HealthUpdate::Dead => "dead",
        }
    }
}

struct RegistryState {
    registered_components: HashSet<SubsystemIdentifier>,
    component_state: Vec<ComponentState>,
    responses_tx: mpsc::Sender<LivenessResponse>,
    responses_rx: Option<mpsc::Receiver<LivenessResponse>>,
    pending_components: Vec<usize>,
    pending_components_notify: Arc<Notify>,
    readiness_notify: Arc<Notify>,
}

impl RegistryState {
    fn new() -> Self {
        let (responses_tx, responses_rx) = mpsc::channel(16);

        Self {
            registered_components: HashSet::new(),
            component_state: Vec::new(),
            responses_tx,
            responses_rx: Some(responses_rx),
            pending_components: Vec::new(),
            pending_components_notify: Arc::new(Notify::new()),
            readiness_notify: Arc::new(Notify::new()),
        }
    }
}

/// A registry of components and their health.
///
/// `HealthRegistry` is responsible for tracking the health of all registered components, by storing both their
/// readiness, which indicates whether or not they're initialized and generally ready to process data, as well as
/// probing their liveness, which indicates if they're currently responding, or able to respond, to requests.
///
/// # Telemetry
///
/// The health registry emits some internal telemetry about the status of registered components. In particular, three
/// metrics are emitted:
///
/// - `health_component_ready`: whether or not a component is ready (`gauge`, `0` for not ready, `1` for ready)
/// - `health_component_live`: whether or not a component is alive (`gauge`, `0` for not alive/unknown, `1` for alive, `-1` for dead)
/// - `health_component_liveness_latency_seconds`: the response latency of the component for liveness probes (`histogram`,
///   in seconds)
///
/// All metrics have a `component_id` tag that corresponds to the name of the component that was given when registering it.
#[derive(Clone)]
pub struct HealthRegistry {
    inner: Arc<Mutex<RegistryState>>,
}

impl HealthRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(RegistryState::new())),
        }
    }

    #[cfg(test)]
    fn state(&self) -> Arc<Mutex<RegistryState>> {
        Arc::clone(&self.inner)
    }

    /// Registers a component with the registry, keyed by its canonical [`SubsystemIdentifier`].
    ///
    /// Returns `None` if a component with the same identifier is already registered. Otherwise, a handle is returned
    /// that must be used by the component to set its readiness as well as respond to liveness probes. See
    /// [`Health::mark_ready`], [`Health::mark_not_ready`], and [`Health::live`] for more information.
    pub fn register_component(&self, id: &SubsystemIdentifier) -> Option<Health> {
        let mut inner = self.inner.lock().unwrap();

        // Make sure we don't already have this component registered.
        if !inner.registered_components.insert(id.clone()) {
            return None;
        }

        // Add the component state.
        let readiness_notify = Arc::clone(&inner.readiness_notify);
        let (state, handle) = ComponentState::new(id.clone(), inner.responses_tx.clone(), readiness_notify);
        let component_id = inner.component_state.len();
        inner.component_state.push(state);

        debug!(component_id, "Registered component '{}'.", id);

        // Mark ourselves as having a pending component that needs to be scheduled.
        inner.pending_components.push(component_id);
        inner.pending_components_notify.notify_one();

        Some(handle)
    }

    /// Gets an API handler for reporting the health of all components.
    ///
    /// This handler exposes routes for querying the readiness and liveness of all registered components. See
    /// [`HealthAPIHandler`] for more information about routes and responses.
    pub fn api_handler(&self) -> HealthAPIHandler {
        HealthAPIHandler::from_state(Arc::clone(&self.inner))
    }

    /// Waits until all registered components are ready.
    ///
    /// If no components are registered, or all currently registered components are ready, the method returns immediately. Otherwise,
    /// the method will return as soon as all registered components transition to ready.
    ///
    /// Note that components can be registered while this method is waiting, which will influence how long this method
    /// takes to return. Callers should ensure that all components have been registered before calling this method.
    pub async fn all_ready(&self) {
        self.all_ready_matching(|_| true).await
    }

    /// Waits until all currently registered components whose name matches `predicate` are ready.
    ///
    /// This is a scoped variant of [`all_ready`][Self::all_ready] that only considers components whose name satisfies
    /// the given predicate, which is useful for waiting on a specific subsystem's components to become ready without
    /// waiting on every other component in the registry.
    ///
    /// If no registered component matches the predicate, the method returns immediately. As with
    /// [`all_ready`][Self::all_ready], components can be registered while this method is waiting, so callers should
    /// ensure all components they care about have been registered before calling this method.
    pub async fn all_ready_matching<F>(&self, predicate: F)
    where
        F: Fn(&SubsystemIdentifier) -> bool,
    {
        let readiness_notify = {
            let inner = self.inner.lock().unwrap();
            Arc::clone(&inner.readiness_notify)
        };

        loop {
            // Register as a waiter _before_ checking to avoid missing notifications during the check.
            let notified = readiness_notify.notified();

            if self.check_ready_matching(&predicate) {
                return;
            }

            notified.await;
        }
    }

    /// Waits until all currently registered components that are strict descendants of `root` are ready.
    ///
    /// This is a convenience wrapper over [`all_ready_matching`][Self::all_ready_matching] for the common case of
    /// waiting on a single subsystem: it matches exactly the components whose identifier is a strict descendant of
    /// `root` (see [`SubsystemIdentifier::is_ancestor_of`]). The same registration caveats as
    /// [`all_ready`][Self::all_ready] apply.
    pub async fn all_ready_under(&self, root: SubsystemIdentifier) {
        self.all_ready_matching(move |id| root.is_ancestor_of(id)).await
    }

    fn check_ready_matching<F>(&self, predicate: &F) -> bool
    where
        F: Fn(&SubsystemIdentifier) -> bool,
    {
        let inner = self.inner.lock().unwrap();
        inner
            .component_state
            .iter()
            .filter(|component| predicate(&component.name))
            .all(|component| component.is_ready())
    }

    /// Returns a JSON snapshot of the current readiness and liveness state of all registered components.
    ///
    /// Each component appears as a key in the returned JSON object, with its `live` and `ready` boolean fields
    /// reflecting the state at the time of the call. This is the same data exposed by the `/ready` and `/live`
    /// HTTP endpoints, but collected in a single pass for use outside of the HTTP handler path (for
    /// example, when building a diagnostic artifact).
    pub fn snapshot_json(&self) -> String {
        #[derive(serde::Serialize)]
        struct ComponentSnapshot {
            live: bool,
            ready: bool,
        }

        let inner = self.inner.lock().unwrap();
        let mut state: std::collections::HashMap<String, ComponentSnapshot> = std::collections::HashMap::new();
        for component in &inner.component_state {
            state.insert(
                component.name.to_string(),
                ComponentSnapshot {
                    live: component.is_live(),
                    ready: component.is_ready(),
                },
            );
        }
        serde_json::to_string_pretty(&state).unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"))
    }

    /// Creates a [`HealthRegistryWorker`] that can be added to a supervisor to run the health registry.
    ///
    /// The worker handles the lifecycle of the health registry runner, including registering the health API routes
    /// dynamically and running the liveness probing event loop.
    pub fn worker(&self) -> HealthRegistryWorker {
        HealthRegistryWorker::new(self.clone())
    }

    pub(crate) fn into_runner(self) -> Result<Runner, GenericError> {
        // Make sure the runner hasn't already been spawned.
        let (responses_rx, pending_components_notify) = {
            let mut inner = self.inner.lock().unwrap();
            let responses_rx = match inner.responses_rx.take() {
                Some(rx) => rx,
                None => return Err(generic_error!("health registry already spawned")),
            };

            let pending_components_notify = Arc::clone(&inner.pending_components_notify);
            (responses_rx, pending_components_notify)
        };

        Ok(Runner::new(self.inner, responses_rx, pending_components_notify))
    }
}

/// A guard that returns the response receiver back to the registry when dropped.
///
/// This allows the health registry runner to be restarted gracefully: whenever the runner task
/// finishes and this guard is dropped (for example, after a shutdown or task cancellation), the
/// receiver is returned to the registry state so that a subsequent call to `spawn()` can succeed.
struct RunnerGuard {
    registry: Arc<Mutex<RegistryState>>,
    responses_rx: Option<mpsc::Receiver<LivenessResponse>>,
}

impl Drop for RunnerGuard {
    fn drop(&mut self) {
        if let Some(rx) = self.responses_rx.take() {
            let mut inner = self.registry.lock().expect("registry state poisoned");
            inner.responses_rx = Some(rx);
            debug!("Returned response receiver to registry state.");
        }
    }
}

#[cfg(test)]
struct RunnerState {
    pending_scheduled_probes: AtomicUsize,
    pending_probe_timeouts: AtomicUsize,
}

#[cfg(test)]
impl RunnerState {
    fn new() -> Self {
        Self {
            pending_scheduled_probes: AtomicUsize::new(0),
            pending_probe_timeouts: AtomicUsize::new(0),
        }
    }

    fn pending_scheduled_probes(&self) -> usize {
        self.pending_scheduled_probes.load(Relaxed)
    }

    fn pending_probe_timeouts(&self) -> usize {
        self.pending_probe_timeouts.load(Relaxed)
    }

    fn increment_pending_scheduled_probes(&self) {
        self.pending_scheduled_probes.fetch_add(1, Relaxed);
    }

    fn increment_pending_probe_timeouts(&self) {
        self.pending_probe_timeouts.fetch_add(1, Relaxed);
    }

    fn decrement_pending_scheduled_probes(&self) {
        self.pending_scheduled_probes.fetch_sub(1, Relaxed);
    }

    fn decrement_pending_probe_timeouts(&self) {
        self.pending_probe_timeouts.fetch_sub(1, Relaxed);
    }
}

pub(super) struct Runner {
    registry: Arc<Mutex<RegistryState>>,
    pending_probes: DelayQueue<usize>,
    pending_timeouts: DelayQueue<usize>,
    guard: RunnerGuard,
    pending_components_notify: Arc<Notify>,
    #[cfg(test)]
    state: Arc<RunnerState>,
}

impl Runner {
    fn new(
        registry: Arc<Mutex<RegistryState>>, responses_rx: mpsc::Receiver<LivenessResponse>,
        pending_components_notify: Arc<Notify>,
    ) -> Self {
        #[cfg(test)]
        let state = Arc::new(RunnerState::new());

        let guard = RunnerGuard {
            registry: Arc::clone(&registry),
            responses_rx: Some(responses_rx),
        };

        Self {
            registry,
            pending_probes: DelayQueue::new(),
            pending_timeouts: DelayQueue::new(),
            guard,
            pending_components_notify,
            #[cfg(test)]
            state,
        }
    }

    #[cfg(test)]
    fn state(&self) -> Arc<RunnerState> {
        Arc::clone(&self.state)
    }

    fn drain_pending_components(&mut self) -> Vec<usize> {
        // Drain all pending components.
        let mut registry = self.registry.lock().unwrap();
        registry.pending_components.drain(..).collect()
    }

    fn send_component_probe_request(&mut self, component_id: usize) -> Option<HealthUpdate> {
        let mut registry = self.registry.lock().unwrap();
        let component_state = &mut registry.component_state[component_id];

        // Check if our component is already dead, in which case we don't need to send a liveness probe.
        if component_state.request_tx.is_closed() {
            debug!(component_name = %component_state.name, "Component is dead, skipping liveness probe.");
            return Some(HealthUpdate::Dead);
        }

        trace!(component_name = %component_state.name, probe_timeout = ?DEFAULT_PROBE_TIMEOUT_DUR, "Sending liveness probe to component.");

        // Our component _isn't_ dead, so try to send a liveness probe to it.
        //
        // We'll register an entry in `pending_timeouts` that automatically marks the component as not live if we don't
        // receive a response to the liveness probe within the timeout duration.
        let timeout_key = self.pending_timeouts.insert(component_id, DEFAULT_PROBE_TIMEOUT_DUR);

        #[cfg(test)]
        self.state.increment_pending_probe_timeouts();

        let request = LivenessRequest::new(component_id, timeout_key);
        if let Err(TrySendError::Closed(request)) = component_state.request_tx.try_send(request) {
            debug!(component_name = %component_state.name, "Component is dead, removing pending timeout.");

            // We failed to send the probe to the component due to the component being dead. We'll drop our pending
            // timeout as we're going to mark this component dead right now.
            //
            // When our send fails due to the channel being full, that's OK: it means it's going to be handled by an
            // existing timeout and will be probed again later.
            self.pending_timeouts.remove(&request.timeout_key);

            #[cfg(test)]
            self.state.decrement_pending_probe_timeouts();

            return Some(HealthUpdate::Dead);
        }

        None
    }

    fn schedule_probe_for_component(&mut self, component_id: usize, duration: Duration) {
        #[cfg(test)]
        self.state.increment_pending_scheduled_probes();

        self.pending_probes.insert(component_id, duration);
    }

    fn schedule_all_existing_components(&mut self, responses_rx: &mut mpsc::Receiver<LivenessResponse>) {
        // First, drain any pending components to avoid scheduling them twice.
        // This handles the case where components were registered before the runner started.
        let _pending = self.drain_pending_components();

        // Drain any queued probe responses from the previous runner. These responses were sent by
        // components before the runner shut down but weren't processed. Processing them now updates
        // `last_response` timestamps, which affects the staleness check below — a response that
        // arrived just before shutdown should count as fresh.
        while let Ok(response) = responses_rx.try_recv() {
            self.handle_component_probe_response(response);
        }

        // Determine which components have stale probe results. Components whose last response is
        // within the probe timeout are considered fresh and their health state is preserved,
        // avoiding unnecessary bursts of failed liveness/readiness probes on runner restart.
        let (component_count, stale_component_ids) = {
            let registry = self.registry.lock().unwrap();
            let now = Instant::now();
            let stale_ids: Vec<usize> = (0..registry.component_state.len())
                .filter(|&id| {
                    let last = registry.component_state[id].last_response;
                    saluki_antithesis::always_or_unreachable!(
                        now >= last,
                        "health probe last-response clock did not move backward"
                    );
                    now.saturating_duration_since(last) >= DEFAULT_PROBE_TIMEOUT_DUR
                })
                .collect();
            (registry.component_state.len(), stale_ids)
        };

        // Only reset health to Unknown for components with stale probe results.
        for &component_id in &stale_component_ids {
            self.process_component_health_update(component_id, HealthUpdate::Unknown);
        }

        // Schedule immediate probes for all components regardless of staleness.
        for component_id in 0..component_count {
            self.schedule_probe_for_component(component_id, Duration::ZERO);
        }

        if component_count > 0 {
            let fresh_count = component_count - stale_component_ids.len();
            debug!(
                component_count,
                fresh_count,
                stale_count = stale_component_ids.len(),
                "Scheduled probes for all existing components."
            );
        }
    }

    fn handle_component_probe_response(&mut self, response: LivenessResponse) {
        let component_id = response.request.component_id;
        let timeout_key = response.request.timeout_key;
        let request_sent = response.request.request_sent;
        let response_sent = response.response_sent;
        let response_latency = response_sent.checked_duration_since(request_sent).unwrap_or_default();

        // Clear any pending timeouts for this component and schedule the next probe.
        let timeout_was_pending = self.pending_timeouts.try_remove(&timeout_key).is_some();
        if !timeout_was_pending {
            let mut registry = self.registry.lock().unwrap();
            let component_state = &mut registry.component_state[component_id];

            debug!(component_name = %component_state.name, "Received probe response for component that already timed out.");
        }

        // Update the component's health to show as alive.
        let update = HealthUpdate::Alive {
            last_response: response_sent,
            last_response_latency: response_latency,
        };
        self.process_component_health_update(component_id, update);

        // Only schedule the next probe if we successfully removed the timeout, meaning it hadn't fired yet.
        // This prevents duplicate probe scheduling when a response arrives after a timeout.
        if timeout_was_pending {
            #[cfg(test)]
            self.state.decrement_pending_probe_timeouts();

            self.schedule_probe_for_component(component_id, DEFAULT_PROBE_BACKOFF_DUR);
        }
    }

    fn handle_component_timeout(&mut self, component_id: usize) {
        // Update the component's health to show as not alive.
        self.process_component_health_update(component_id, HealthUpdate::Unknown);

        // Schedule the next probe for this component.
        self.schedule_probe_for_component(component_id, DEFAULT_PROBE_BACKOFF_DUR);
    }

    fn process_component_health_update(&mut self, component_id: usize, update: HealthUpdate) {
        // Update the component's health state based on the given update.
        let mut registry = self.registry.lock().unwrap();
        let component_state = &mut registry.component_state[component_id];
        trace!(component_name = %component_state.name, status = update.as_str(), "Updating component health status.");

        match update {
            HealthUpdate::Alive {
                last_response,
                last_response_latency,
            } => component_state.mark_live(last_response, last_response_latency),
            HealthUpdate::Unknown => component_state.mark_not_live(),
            HealthUpdate::Dead => component_state.mark_dead(),
        }
    }

    async fn run<F: Future<Output = ()>>(mut self, shutdown: F) {
        info!("Health checker running.");

        // Take the response receiver out of the guard so we can use it in the select loop.
        // It will be put back when the guard is dropped.
        let mut responses_rx = self
            .guard
            .responses_rx
            .take()
            .expect("responses_rx should always be Some when Runner is created");

        // Schedule probes for all existing components. This allows the runner to "pick up where it
        // left off" after a restart - any components that were registered before the runner was
        // restarted will be immediately probed.
        self.schedule_all_existing_components(&mut responses_rx);

        // Pin the shutdown future so we can poll it in the select loop.
        pin!(shutdown);

        loop {
            select! {
                // Shutdown signal received - exit the run loop gracefully.
                _ = &mut shutdown => {
                    info!("Health checker shutting down.");
                    break;
                },

                // A component has been scheduled to have a liveness probe sent to it.
                Some(entry) = self.pending_probes.next() => {
                    #[cfg(test)]
                    self.state.decrement_pending_scheduled_probes();

                    let component_id = entry.into_inner();
                    if let Some(health_update) = self.send_component_probe_request(component_id) {
                        // If we got a health update for this component, that means we detected that it's dead, so we need
                        // to do an out-of-band update to its health.
                        self.process_component_health_update(component_id, health_update);
                    }
                },

                // A component's outstanding liveness probe has expired.
                Some(entry) = self.pending_timeouts.next() => {
                    #[cfg(test)]
                    self.state.decrement_pending_probe_timeouts();

                    let component_id = entry.into_inner();
                    self.handle_component_timeout(component_id);
                },

                // A probe response has been received.
                Some(response) = responses_rx.recv() => {
                    self.handle_component_probe_response(response);
                },

                // A component is pending finalization of their registration.
                _ = self.pending_components_notify.notified() => {
                    // Drain all pending components, give them a clean initial state of "unknown", and immediately schedule a probe for them.
                    let pending_component_ids = self.drain_pending_components();
                    for pending_component_id in pending_component_ids {
                        self.process_component_health_update(pending_component_id, HealthUpdate::Unknown);
                        self.schedule_probe_for_component(pending_component_id, Duration::ZERO);
                    }
                },
            }
        }

        // Put the receiver back in the guard so it can be returned to the registry state when dropped.
        self.guard.responses_rx = Some(responses_rx);

        // When we exit the loop, the RunnerGuard will be dropped, returning the response receiver
        // back to the registry state so that a subsequent spawn() can succeed.
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use futures::FutureExt as _;
    use saluki_metrics::test::TestRecorder;
    use tokio::sync::oneshot;
    use tokio_test::{
        assert_pending, assert_ready,
        task::{spawn, Spawn},
    };

    use super::*;

    const COMPONENT_ID: &str = "test_component";

    #[track_caller]
    fn initialize_registry_with_component(
        component_id: &str,
    ) -> (
        Health,
        Spawn<impl Future<Output = ()>>,
        Arc<Mutex<RegistryState>>,
        Arc<RunnerState>,
    ) {
        let registry = HealthRegistry::new();
        let registry_state = registry.state();

        // Add our component to the registry:
        let handle = registry
            .register_component(&SubsystemIdentifier::from_dotted(component_id))
            .unwrap();

        // Extract the registry runner task and poll it until it's quiesced.
        //
        // This ensures that the component is registered, and that it schedules/sends an initial probe request to the component:
        let runner = registry.into_runner().expect("should not fail to create runner");
        let runner_state = runner.state();

        // Create a shutdown future that never resolves (for tests that don't need shutdown).
        let shutdown = std::future::pending();
        let registry_task = spawn(runner.run(shutdown));

        (handle, registry_task, registry_state, runner_state)
    }

    #[track_caller]
    fn drive_until_quiesced<F: Future<Output = ()>>(task: &mut Spawn<F>) {
        assert_pending!(task.poll());
        while task.is_woken() {
            assert_pending!(task.poll());
        }
    }

    fn component_live(state: &Mutex<RegistryState>, component_id: &str) -> bool {
        let state = state.lock().unwrap();
        let target = SubsystemIdentifier::from_dotted(component_id);
        state
            .component_state
            .iter()
            .find(|state| state.name == target)
            .map(|state| state.is_live())
            .unwrap()
    }

    #[test]
    fn basic_registration() {
        let registry = HealthRegistry::new();
        assert!(registry
            .register_component(&SubsystemIdentifier::from_dotted(COMPONENT_ID))
            .is_some());
    }

    #[test]
    fn duplicate_component_registration_fails() {
        let registry = HealthRegistry::new();

        // Registering the same component twice should fail:
        assert!(registry
            .register_component(&SubsystemIdentifier::from_dotted(COMPONENT_ID))
            .is_some());
        assert!(registry
            .register_component(&SubsystemIdentifier::from_dotted(COMPONENT_ID))
            .is_none());
    }

    #[test]
    fn duplicate_runner_creation_fails_while_running() {
        let registry = HealthRegistry::new();
        let registry2 = registry.clone();

        // First runner creation should succeed. We hold on to it so the RunnerGuard doesn't
        // return the receiver back to the registry state.
        let _runner = registry.into_runner().expect("first runner creation should succeed");

        // Second creation should fail while the first runner still holds the receiver.
        assert!(registry2.into_runner().is_err());
    }

    #[tokio::test]
    async fn registry_can_be_respawned_after_shutdown() {
        let registry = HealthRegistry::new();
        let registry2 = registry.clone();
        let registry3 = registry.clone();

        // First runner creation should succeed.
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let runner = registry.into_runner().expect("first runner creation should succeed");

        // Run the runner on a spawned task so we can trigger shutdown.
        let join_handle = tokio::spawn(runner.run(shutdown_rx.map(|_| ())));

        // Trigger shutdown.
        let _ = shutdown_tx.send(());

        // Wait for the runner to stop.
        join_handle.await.expect("runner should complete without panic");

        // Now we should be able to create a runner again (the RunnerGuard returned the receiver).
        let _runner2 = registry2
            .into_runner()
            .expect("should be able to create runner after shutdown");

        // But not a third time while the second runner holds the receiver.
        assert!(
            registry3.into_runner().is_err(),
            "should not be able to create runner while one exists"
        );
    }

    #[test]
    fn readiness() {
        let registry = HealthRegistry::new();

        // An empty registry is always ready, so `all_ready` resolves immediately:
        let mut all_ready_fut = spawn(registry.all_ready());
        assert_ready!(all_ready_fut.poll());

        // Components start out as not ready, so adding this component changes the registry to not ready overall:
        let mut handle = registry
            .register_component(&SubsystemIdentifier::from_dotted(COMPONENT_ID))
            .unwrap();

        let mut all_ready_fut = spawn(registry.all_ready());
        assert_pending!(all_ready_fut.poll());

        // Now mark the component as ready. `all_ready` should resolve on the next poll:
        handle.mark_ready();

        assert!(all_ready_fut.is_woken());
        assert_ready!(all_ready_fut.poll());

        // Ensure a fresh `all_ready` call immediately observes all components being ready:
        let mut all_ready_fut = spawn(registry.all_ready());
        assert_ready!(all_ready_fut.poll());

        // Finally, make sure that the readiness state isn't latched, as `all_ready` should always reflect the current state:
        handle.mark_not_ready();

        let mut all_ready_fut = spawn(registry.all_ready());
        assert_pending!(all_ready_fut.poll());
    }

    #[test]
    fn readiness_telemetry_tracks_component_ready_gauge() {
        // Verifies the documented `health_component_ready` telemetry: a `component_id`-tagged gauge set
        // to 1 when the component is ready and 0 when it is not.
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        // Register the component only after installing the recorder so its telemetry binds to it.
        let registry = HealthRegistry::new();
        let mut handle = registry
            .register_component(&SubsystemIdentifier::from_dotted(COMPONENT_ID))
            .unwrap();

        let ready_gauge = || recorder.gauge((Telemetry::component_ready_name(), &[("component_id", COMPONENT_ID)]));

        // Components start out not ready.
        assert_eq!(ready_gauge(), Some(0.0));

        handle.mark_ready();
        assert_eq!(ready_gauge(), Some(1.0));

        handle.mark_not_ready();
        assert_eq!(ready_gauge(), Some(0.0));
    }

    #[tokio::test(start_paused = true)]
    async fn liveness_telemetry_records_live_gauge_and_latency_histogram() {
        // Verifies the documented `health_component_live` gauge (1 = alive, 0 = unknown, -1 = dead) and
        // `health_component_liveness_latency_seconds` histogram, both tagged with `component_id`.
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);

        // Register and start the runner after installing the recorder so the telemetry binds to it.
        let registry = HealthRegistry::new();
        let registry_state = registry.state();
        let mut handle = registry
            .register_component(&SubsystemIdentifier::from_dotted(COMPONENT_ID))
            .unwrap();
        let runner = registry.into_runner().expect("should not fail to create runner");
        let mut registry_task = spawn(runner.run(std::future::pending::<()>()));

        let live_gauge = || recorder.gauge((Telemetry::component_live_name(), &[("component_id", COMPONENT_ID)]));
        let latency_samples = || {
            recorder.histogram((
                Telemetry::component_liveness_latency_seconds_name(),
                &[("component_id", COMPONENT_ID)],
            ))
        };

        // Drive the runner so it registers the component and sends the initial liveness probe.
        let mut live_future = spawn(handle.live());
        assert_pending!(live_future.poll());
        drive_until_quiesced(&mut registry_task);

        // No probe response has been handled yet: the component isn't live and no latency was recorded.
        assert!(!component_live(&registry_state, COMPONENT_ID));
        assert_eq!(live_gauge(), Some(0.0));
        assert_eq!(latency_samples(), Some(Vec::new()));

        // Respond to the probe; the runner then observes the response and marks the component live.
        assert!(live_future.is_woken());
        assert_ready!(live_future.poll());
        assert!(registry_task.is_woken());
        drive_until_quiesced(&mut registry_task);

        assert!(component_live(&registry_state, COMPONENT_ID));
        assert_eq!(live_gauge(), Some(1.0));

        // Exactly one probe response was handled, so exactly one latency sample was recorded.
        let samples = latency_samples().expect("liveness latency histogram should be registered");
        assert_eq!(
            samples.len(),
            1,
            "handling one probe response must record exactly one liveness latency sample"
        );
        assert!(samples[0] >= 0.0, "recorded liveness latency must be non-negative");
    }

    #[tokio::test(start_paused = true)]
    async fn component_responds_before_timeout() {
        // Create our registry with a registered component:
        let (mut handle, mut registry, registry_state, runner_state) = initialize_registry_with_component(COMPONENT_ID);

        // Manually create our `live` call and ensure that it's not ready yet, as the registry task has not yet been driven,
        // which means the component hasn't been registered yet and no probe request has been sent:
        let mut live_future = spawn(handle.live());
        assert_pending!(live_future.poll());
        assert_eq!(runner_state.pending_probe_timeouts(), 0);
        assert_eq!(runner_state.pending_scheduled_probes(), 0);

        // Drive our registry task until it us quiesced to ensure the component is registered and that a probe request is sent:
        drive_until_quiesced(&mut registry);
        assert_eq!(runner_state.pending_probe_timeouts(), 1);
        assert_eq!(runner_state.pending_scheduled_probes(), 0);

        // Ensure our component is not live since, despite being registered, we haven't received a probe response for it yet:
        assert!(!component_live(&registry_state, COMPONENT_ID));

        // After polling the registry task, we should have sent a probe request which will have now woken up our `live` future.
        //
        // Poll the future which should then respond to the probe request:
        assert!(live_future.is_woken());
        assert_ready!(live_future.poll());

        // The registry task should have been woken by the probe response.
        //
        // Drive the registry task until it is quiesced and ensure that the component is now live:
        assert!(registry.is_woken());
        drive_until_quiesced(&mut registry);

        assert!(component_live(&registry_state, COMPONENT_ID));

        // Since the probe response was received, we should have a pending schedule probe now since this is a "normal" probe now,
        // and isn't the initial probe request which is scheduled immediately:
        assert_eq!(runner_state.pending_probe_timeouts(), 0);
        assert_eq!(runner_state.pending_scheduled_probes(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn component_responds_after_timeout() {
        // Create our registry with a registered component:
        let (mut handle, mut registry, registry_state, runner_state) = initialize_registry_with_component(COMPONENT_ID);

        // Manually create our `live` call and ensure that it's not ready yet, as the registry task has not yet been driven,
        // which means the component hasn't been registered yet and no probe request has been sent:
        let mut live_future = spawn(handle.live());
        assert_pending!(live_future.poll());
        assert_eq!(runner_state.pending_probe_timeouts(), 0);
        assert_eq!(runner_state.pending_scheduled_probes(), 0);

        // Drive our registry task until it us quiesced to ensure the component is registered and that a probe request is sent:
        drive_until_quiesced(&mut registry);
        assert_eq!(runner_state.pending_probe_timeouts(), 1);
        assert_eq!(runner_state.pending_scheduled_probes(), 0);

        // Ensure our component is not live since, despite being registered, we haven't received a probe response for it yet:
        assert!(!component_live(&registry_state, COMPONENT_ID));

        // After polling the registry task, we should have sent a probe request which will have now woken up
        // our `live` future, but we won't yet poll it. In fact, we'll advance time _past_ the probe timeout to simulate
        // the probe timeout expiring:
        assert!(live_future.is_woken());
        assert!(!registry.is_woken());

        tokio::time::advance(DEFAULT_PROBE_TIMEOUT_DUR + Duration::from_secs(1)).await;

        // The registry task should have been woken by the probe timeout expiring.
        //
        // Drive the registry task until it is quiesced and ensure that the component is still not live:
        assert!(registry.is_woken());
        drive_until_quiesced(&mut registry);

        assert!(!component_live(&registry_state, COMPONENT_ID));

        // Since the probe response was not received, we should have a pending schedule probe now since this is a "normal" probe now,
        // and isn't the initial probe request which is scheduled immediately:
        assert_eq!(runner_state.pending_probe_timeouts(), 0);
        assert_eq!(runner_state.pending_scheduled_probes(), 1);

        // Now, we'll actually drive the `live` future to respond to the probe request, which should mark the component as live:
        assert_ready!(live_future.poll());

        assert!(registry.is_woken());
        drive_until_quiesced(&mut registry);

        assert!(component_live(&registry_state, COMPONENT_ID));

        // However, since the first probe response timed out, and we haven't yet fired off our scheduled probe, receiving this late
        // response should not trigger the scheduling of another probe:
        assert_eq!(runner_state.pending_probe_timeouts(), 0);
        assert_eq!(runner_state.pending_scheduled_probes(), 1);
    }

    #[track_caller]
    #[expect(clippy::type_complexity, reason = "a test helper that returns each part it builds")]
    fn initialize_registry_with_component_and_shutdown(
        component_id: &str,
    ) -> (
        Health,
        Spawn<impl Future<Output = ()>>,
        Arc<Mutex<RegistryState>>,
        Arc<RunnerState>,
        oneshot::Sender<()>,
    ) {
        let registry = HealthRegistry::new();
        let registry_state = registry.state();
        let handle = registry
            .register_component(&SubsystemIdentifier::from_dotted(component_id))
            .unwrap();
        let runner = registry.into_runner().expect("should not fail to create runner");
        let runner_state = runner.state();

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let registry_task = spawn(runner.run(shutdown_rx.map(|_| ())));

        (handle, registry_task, registry_state, runner_state, shutdown_tx)
    }

    #[tokio::test(start_paused = true)]
    async fn respawn_preserves_fresh_component_health() {
        // Create our registry with a registered component and drive the runner until the initial probe is sent:
        let (mut handle, mut registry, registry_state, _runner_state, shutdown_tx) =
            initialize_registry_with_component_and_shutdown(COMPONENT_ID);
        drive_until_quiesced(&mut registry);

        // Respond to the probe request so the component becomes live:
        let mut live_future = spawn(handle.live());
        assert_ready!(live_future.poll());
        drive_until_quiesced(&mut registry);
        assert!(component_live(&registry_state, COMPONENT_ID));

        // Shut down the runner gracefully, which returns the response receiver to the registry state:
        let _ = shutdown_tx.send(());
        assert_ready!(registry.poll());

        // Respawn the runner immediately (no time advance), so the probe result is still fresh:
        let registry = HealthRegistry {
            inner: Arc::clone(&registry_state),
        };
        let runner = registry
            .into_runner()
            .expect("should be able to respawn after shutdown");
        let _runner_state = runner.state();
        let mut registry = spawn(runner.run(std::future::pending()));
        drive_until_quiesced(&mut registry);

        // The component's health should be preserved as Live since its last response is fresh:
        assert!(component_live(&registry_state, COMPONENT_ID));
    }

    #[tokio::test(start_paused = true)]
    async fn respawn_resets_stale_component_health() {
        // Create our registry with a registered component and drive the runner until the initial probe is sent:
        let (mut handle, mut registry, registry_state, _runner_state, shutdown_tx) =
            initialize_registry_with_component_and_shutdown(COMPONENT_ID);
        drive_until_quiesced(&mut registry);

        // Respond to the probe request so the component becomes live:
        let mut live_future = spawn(handle.live());
        assert_ready!(live_future.poll());
        drive_until_quiesced(&mut registry);
        assert!(component_live(&registry_state, COMPONENT_ID));

        // Shut down the runner gracefully, which returns the response receiver to the registry state:
        let _ = shutdown_tx.send(());
        assert_ready!(registry.poll());

        // Advance time past the probe timeout so the last response becomes stale:
        tokio::time::advance(DEFAULT_PROBE_TIMEOUT_DUR + Duration::from_secs(1)).await;

        // Respawn the runner. The stale component should be reset to Unknown:
        let registry = HealthRegistry {
            inner: Arc::clone(&registry_state),
        };
        let runner = registry
            .into_runner()
            .expect("should be able to respawn after shutdown");
        let _runner_state = runner.state();
        let mut registry = spawn(runner.run(std::future::pending()));
        drive_until_quiesced(&mut registry);

        // The component's health should have been reset to Unknown since its last response is stale:
        assert!(!component_live(&registry_state, COMPONENT_ID));
    }

    fn component_dead(state: &Mutex<RegistryState>, component_id: &str) -> bool {
        let state = state.lock().unwrap();
        let target = SubsystemIdentifier::from_dotted(component_id);
        state
            .component_state
            .iter()
            .find(|state| state.name == target)
            .map(|state| state.health == HealthState::Dead)
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn live_never_resolves_after_responder_is_taken() {
        let (mut handle, mut registry, _registry_state, _runner_state) =
            initialize_registry_with_component(COMPONENT_ID);
        let _responder = handle.take_liveness_responder().expect("responder should be present");
        assert!(handle.take_liveness_responder().is_none());

        // Send a probe. The handle no longer owns the probe channel, so `live` must not answer it.
        drive_until_quiesced(&mut registry);

        let mut live_future = spawn(handle.live());
        assert_pending!(live_future.poll());
    }

    #[tokio::test(start_paused = true)]
    async fn responder_answers_probes_while_driven_future_waits() {
        let (mut handle, mut registry, registry_state, _runner_state) =
            initialize_registry_with_component(COMPONENT_ID);
        let responder = handle.take_liveness_responder().expect("responder should be present");

        // The driven future waits on a channel that nothing sends to yet. This models a component that waits for room
        // in a full downstream channel.
        let (unblock_tx, unblock_rx) = oneshot::channel::<u32>();
        let mut driven = spawn(responder.drive(async move { unblock_rx.await.unwrap() }));
        assert_pending!(driven.poll());

        // Send a probe. The responder must answer it, even though the driven future is still waiting.
        drive_until_quiesced(&mut registry);
        assert!(!component_live(&registry_state, COMPONENT_ID));

        assert!(driven.is_woken());
        assert_pending!(driven.poll());

        assert!(registry.is_woken());
        drive_until_quiesced(&mut registry);
        assert!(component_live(&registry_state, COMPONENT_ID));

        // Once the driven future completes, `drive` returns its output.
        unblock_tx.send(42).unwrap();
        assert!(driven.is_woken());
        assert_eq!(assert_ready!(driven.poll()), 42);
    }

    #[tokio::test(start_paused = true)]
    async fn component_is_dead_after_driven_future_completes() {
        let (mut handle, mut registry, registry_state, _runner_state) =
            initialize_registry_with_component(COMPONENT_ID);
        let responder = handle.take_liveness_responder().expect("responder should be present");

        // The driven future completes at once, which drops the responder and closes the probe channel.
        let mut driven = spawn(responder.drive(async {}));
        assert_ready!(driven.poll());

        // The handle is still alive, but nothing answers probes any more, so the registry marks the component as dead.
        drive_until_quiesced(&mut registry);
        assert!(component_dead(&registry_state, COMPONENT_ID));
        drop(handle);
    }
}
