//! External resource management.

use std::{
    any::{Any, TypeId},
    fmt, mem,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use saluki_common::collections::FastHashMap;
use saluki_error::GenericError;
use serde::Serialize;
use snafu::Snafu;
use stringtheory::MetaString;
use tracing::{debug, warn};

use crate::{runtime::process::Id as ProcessId, support::SubsystemIdentifier};

mod api;
pub use self::api::{ResourceRegistryAPIHandler, ResourceRegistryState};

mod sublease;
use self::sublease::SubleaseLedger;
pub use self::sublease::{Sublease, Subleases};

mod worker;
pub use self::worker::ResourceRegistryWorker;

#[cfg(test)]
mod tests;

/// The kind of an external resource.
///
/// Deliberately a closed set: the registry coordinates a known, bounded collection of scarce things, so introducing a
/// kind is a design decision that belongs here rather than in a downstream crate. This names the kind only; it implies
/// no dependency on the types that implement it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    /// A bound network socket.
    Socket,

    /// A synthetic kind for exercising cross-kind behavior in tests.
    #[cfg(test)]
    Test,
}

impl ResourceKind {
    /// Returns the string representation of this kind.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Socket => "socket",
            #[cfg(test)]
            Self::Test => "test",
        }
    }
}

impl fmt::Display for ResourceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A specification naming one resource, and the blueprint for creating it.
///
/// A specification describes *what* to create without creating it, so it can be built and compared long before the
/// underlying resource exists. It also names exactly one resource type, which is what keeps two callers from acquiring
/// the same resource as two different types: there is no way to express the mismatch.
#[async_trait]
pub trait ResourceSpecification: Clone + fmt::Debug + Send + Sync + 'static {
    /// Type of the resource this specification creates.
    type Resource: Send + 'static;

    /// Kind of the resource this specification names.
    const KIND: ResourceKind;

    /// Returns the key for the resource this specification names.
    ///
    /// Keys must be unique within their kind: two specifications of the same kind that yield the same key are
    /// understood to name the same underlying scarce thing and will conflict with each other. Keys of different kinds
    /// never collide, so a key only has to distinguish a resource from its siblings.
    ///
    /// Only the parts of a specification that identify the underlying thing belong in the key. Settings that do not
    /// change *which* resource is named should be left out, so that two specifications differing only in their
    /// settings are correctly recognized as naming the same resource.
    fn key(&self) -> MetaString;

    /// Creates the resource.
    ///
    /// A resource that is only meaningful as a set of underlying handles -- several sockets bound to one address with
    /// `SO_REUSEPORT`, say -- holds all of them itself. Creating them together in a single call is what makes them
    /// atomic: if any one fails, this returns an error and nothing is registered.
    ///
    /// `subleases` issues subleases on the resource, for a resource that hands out subresources able to outlive the
    /// lease they came from -- a connectionless listener lending the bound socket underneath it to every stream it
    /// yields, say. Keep it on the resource and issue one per subresource; outstanding subleases keep the resource
    /// from being handed to another acquirer. A resource that is never subdivided has no use for it.
    ///
    /// # Errors
    ///
    /// If the resource can't be created, an error is returned and nothing is registered.
    async fn create(&self, subleases: Subleases) -> Result<Self::Resource, GenericError>;

    /// Prepares a returning resource for its next holder.
    ///
    /// Called once a returned resource has no subleases outstanding, immediately before it is handed to its next
    /// holder -- so it runs knowing the previous holder is genuinely finished, including with anything it lent out.
    /// Implement this only for a resource
    /// that accumulates state over the course of a single lease and must start clean for the next one -- a listener
    /// tracking how many of its pre-bound sockets it has handed out, for example. Everything the resource is *for*,
    /// such as the sockets themselves, must survive: the point of the registry is that it outlives its holders.
    ///
    /// Defaults to doing nothing, which is right for a resource that carries no per-lease state.
    ///
    /// This is deliberately infallible. A resource that can't be made fit for reuse should be
    /// [`discard`][ResourceLease::discard]ed by its holder instead, so the next acquisition builds a fresh one.
    ///
    /// # Panics
    ///
    /// Don't. A panic here aborts the acquisition that triggered it, and the resource goes back to the registry
    /// intact but only partly reset, so the next acquisition gets the same resource and runs the same reset again.
    fn reset(_resource: &mut Self::Resource) {}
}

/// An error that occurred while acquiring a resource.
#[derive(Debug, Snafu)]
#[snafu(context(suffix(false)))]
pub enum AcquireError {
    /// The resource is already leased by something else in this process.
    #[snafu(display(
        "{} resource '{}' is already leased by '{}' (acquired by process {})",
        kind,
        key,
        owner,
        acquisition_process_id.as_usize()
    ))]
    AlreadyLeased {
        /// Kind of the resource.
        kind: ResourceKind,

        /// Key of the resource.
        key: MetaString,

        /// Rendered identity of the subsystem holding the resource.
        ///
        /// This is the authoritative answer to who holds the resource. Rendered rather than kept as a
        /// [`SubsystemIdentifier`], which stores enough segments inline to make this error large enough to slow down
        /// every `Result` that carries it.
        owner: MetaString,

        /// Identifier of the process that acquired the resource.
        acquisition_process_id: ProcessId,
    },

    /// The key is registered, but holds a different type of resource.
    ///
    /// Two specifications of the same kind produced the same key while naming different resource types, which means
    /// their keys are not as unique as they need to be.
    #[snafu(display(
        "{} resource '{}' is registered as `{}`, but was requested as `{}`",
        kind,
        key,
        existing_type,
        requested_type
    ))]
    TypeMismatch {
        /// Kind of the resource.
        kind: ResourceKind,

        /// Key of the resource.
        key: MetaString,

        /// Type the resource was registered as.
        existing_type: &'static str,

        /// Type the resource was requested as.
        requested_type: &'static str,
    },

    /// The resource could not be created.
    #[snafu(display("failed to create {} resource '{}': {}", kind, key, source))]
    CreationFailed {
        /// Kind of the resource.
        kind: ResourceKind,

        /// Key of the resource.
        key: MetaString,

        /// Source of the error.
        source: GenericError,
    },
}

/// Identifies one registry entry.
///
/// Keying on the kind as well as the key means a kind namespaces its own keys, so two unrelated resource families can
/// never collide on a coincidentally equal key. It stays deliberately coarser than the resource type: two
/// representations of the same scarce thing must collide, and keying by type would let each of them claim it.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct EntryKey {
    kind: ResourceKind,
    key: MetaString,
}

impl EntryKey {
    fn new<S: ResourceSpecification>(spec: &S) -> Self {
        Self {
            kind: S::KIND,
            key: spec.key(),
        }
    }
}

impl fmt::Display for EntryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind, self.key)
    }
}

/// Identity of whatever currently holds a resource.
#[derive(Clone, Debug)]
struct LeaseInfo {
    owner: SubsystemIdentifier,
    acquisition_process_id: ProcessId,
}

impl LeaseInfo {
    fn from_owner(owner: &SubsystemIdentifier) -> Self {
        Self {
            owner: owner.clone(),
            acquisition_process_id: ProcessId::current(),
        }
    }
}

/// RAII guard to disarm in-progress leases when resource creation fails to run to completion.
///
/// [`ResourceRegistry::acquire`] marks an entry as [`EntryState::Creating`] before awaiting
/// [`ResourceSpecification::create`], and
/// that await is a cancellation point: a supervisor aborts a worker that is still initializing when shutdown arrives,
/// so a builder's acquisition can be dropped partway through. Without this guard the claim would outlive the
/// acquisition and block the key for the life of the process.
struct ClaimCreationGuard<'a> {
    registry: &'a ResourceRegistry,
    key: &'a EntryKey,
    armed: bool,
}

impl<'a> ClaimCreationGuard<'a> {
    /// Creates a new guard for the given key in the armed state.
    fn from_key(registry: &'a ResourceRegistry, key: &'a EntryKey) -> Self {
        Self {
            registry,
            key,
            armed: true,
        }
    }

    /// Disarm and consume the guard.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ClaimCreationGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let mut state = self.registry.inner.lock().unwrap();

        // Only take back a claim that is still ours to take back.
        if matches!(
            state.entries.get(self.key).map(|entry| &entry.state),
            Some(EntryState::Creating(_))
        ) {
            debug!(key = %self.key, "Resource creation was cancelled. Releasing the claim on its key.");
            state.entries.remove(self.key);
        }
    }
}

/// RAII guard to release a claim on an existing entry when an acquisition doesn't run to completion.
///
/// [`ResourceRegistry::acquire`] claims an idle or discarded entry before awaiting its outstanding subleases, and that
/// await is a cancellation point. Without this guard the claim would outlive the acquisition and block the key for the
/// life of the process.
///
/// Unlike [`ClaimCreationGuard`], this only ever clears a flag: the entry keeps whatever it was holding for the whole
/// wait, so there is no path here that can drop a resource and release the underlying resource. A tombstone left
/// behind by a cancelled acquisition costs nothing beyond its entry, and the next acquirer clears it.
struct ClaimedEntryGuard<'a> {
    registry: &'a ResourceRegistry,
    key: &'a EntryKey,
    armed: bool,
}

impl<'a> ClaimedEntryGuard<'a> {
    /// Creates a new guard for the given key in the armed state.
    fn from_key(registry: &'a ResourceRegistry, key: &'a EntryKey) -> Self {
        Self {
            registry,
            key,
            armed: true,
        }
    }

    /// Disarm and consume the guard.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for ClaimedEntryGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }

        let mut state = self.registry.inner.lock().unwrap();
        if let Some(entry) = state.entries.get_mut(self.key) {
            debug!(key = %self.key, "Resource acquisition was cancelled. Releasing the claim on its entry.");
            entry.release_claim();
        }
    }
}

/// Lifecycle state of a registry entry.
enum EntryState {
    /// The resource is held by the registry.
    ///
    /// `claimed_by` is set while an acquisition waits for outstanding subleases to be returned: the resource is still
    /// right here, but it is already spoken for. Keeping the resource in the entry rather than moving it into the
    /// waiting acquisition is deliberate -- it means no code path, including a cancelled acquisition, can drop it and
    /// release the underlying resource.
    Idle {
        value: Box<dyn Any + Send>,
        claimed_by: Option<LeaseInfo>,
    },

    /// Creation is in flight. The entry holds nothing yet, but is already spoken for.
    Creating(LeaseInfo),

    /// The resource is lent out.
    Leased(LeaseInfo),

    /// The resource was discarded while it still had subleases outstanding.
    ///
    /// A tombstone: the resource itself is gone, but the things it lent out are not, and for a subdivided resource
    /// those are what hold the underlying resource open -- a connectionless listener's socket stays bound and
    /// receiving for as long as a stream is reading it. The entry stays behind to keep the key reserved until they
    /// come back, because building a replacement in the meantime would put two of the resource in the world at once.
    ///
    /// `claimed_by` works as it does for [`Idle`][Self::Idle], serializing acquirers waiting on the same key. The
    /// acquisition that wins the wait replaces this entry with one of its own.
    Discarded { claimed_by: Option<LeaseInfo> },
}

impl EntryState {
    fn holder(&self) -> Option<&LeaseInfo> {
        match self {
            Self::Idle { claimed_by, .. } | Self::Discarded { claimed_by } => claimed_by.as_ref(),
            Self::Creating(info) | Self::Leased(info) => Some(info),
        }
    }
}

/// One resource registered under a single key.
struct Entry {
    type_id: TypeId,
    type_name: &'static str,
    spec_desc: String,
    state: EntryState,
    acquisitions: u64,

    /// Subleases taken out on this resource.
    ///
    /// Lives on the entry rather than on any one lease: a sublease can outlive the head lease that issued it, and the
    /// resource keeps its [`Subleases`] across every lease it is handed out under.
    subleases: Arc<SubleaseLedger>,
}

impl Entry {
    fn new<S: ResourceSpecification>(spec: &S, lease_info: LeaseInfo) -> Self {
        Self {
            type_id: TypeId::of::<S::Resource>(),
            type_name: std::any::type_name::<S::Resource>(),
            spec_desc: format!("{:?}", spec),
            state: EntryState::Creating(lease_info),
            acquisitions: 0,
            subleases: SubleaseLedger::new(),
        }
    }

    /// Reported lifecycle state of this entry.
    fn state_name(&self) -> &'static str {
        match &self.state {
            // The head lease is back, but the resource isn't available until its subleases are too.
            EntryState::Idle { .. } if self.subleases.outstanding() > 0 => "subleased",
            EntryState::Idle { .. } => "idle",
            EntryState::Creating(_) => "creating",
            EntryState::Leased(_) => "leased",
            EntryState::Discarded { .. } => "discarded",
        }
    }

    /// Claims this entry for an acquisition, or explains why it can't be claimed.
    ///
    /// Nothing is handed over here. Either way the caller has to wait for any outstanding subleases first, and that
    /// wait happens with the registry lock released, so this returns the entry's sublease ledger to wait on alongside
    /// what to do once it settles.
    fn claim<S: ResourceSpecification>(
        &mut self, key: &EntryKey, new_spec: &S, lease_info: LeaseInfo,
    ) -> Result<Claim, AcquireError> {
        let already_leased = |holder: &LeaseInfo| AcquireError::AlreadyLeased {
            kind: S::KIND,
            key: key.key.clone(),
            owner: MetaString::from(holder.owner.to_string()),
            acquisition_process_id: holder.acquisition_process_id,
        };

        // A discarded entry holds no resource, only the key, so there is nothing here to type-check against or to
        // hand over: whoever wins the wait builds fresh from their own specification. Checking the type of a resource
        // that has already been dropped would refuse an acquisition over a resource that no longer exists.
        if let EntryState::Discarded { claimed_by } = &mut self.state {
            if let Some(holder) = claimed_by.as_ref() {
                return Err(already_leased(holder));
            }

            *claimed_by = Some(lease_info);

            return Ok(Claim::Rebuild(Arc::clone(&self.subleases)));
        }

        if self.type_id != TypeId::of::<S::Resource>() {
            return Err(AcquireError::TypeMismatch {
                kind: S::KIND,
                key: key.key.clone(),
                existing_type: self.type_name,
                requested_type: std::any::type_name::<S::Resource>(),
            });
        }

        if let Some(holder) = self.state.holder() {
            return Err(already_leased(holder));
        }

        // The key identifies the resource, so a specification differing only in its settings still names this same
        // resource. Hand back what exists rather than rebuilding it, but say so, since the new settings have no effect.
        let new_spec_desc = format!("{:?}", new_spec);
        if self.spec_desc != new_spec_desc {
            warn!(
                %key,
                existing = %self.spec_desc,
                requested = %new_spec_desc,
                "Resource acquired with a different specification than it was created with. Using the existing resource; \
                 the requested specification has no effect."
            );
        }

        // `holder` returned `None` just above, and the discarded case returned earlier, so the entry is idle and
        // unclaimed.
        match &mut self.state {
            EntryState::Idle { claimed_by, .. } => *claimed_by = Some(lease_info),
            _ => unreachable!("entry without a holder is idle or discarded"),
        }

        Ok(Claim::HandOver(Arc::clone(&self.subleases)))
    }

    /// Hands a claimed resource to its acquirer.
    ///
    /// Runs once every sublease has been returned, so the previous holder is genuinely finished with the resource --
    /// including with anything it lent out.
    ///
    /// Resetting the resource is the caller's job, not this method's: [`ResourceSpecification::reset`] is
    /// implementor-supplied code, and running it here would run it while the registry lock is held and while the
    /// resource is owned by nothing but a local. See [`ResourceRegistry::acquire`].
    fn hand_over<S: ResourceSpecification>(
        &mut self, registry: &ResourceRegistry, key: &EntryKey,
    ) -> ResourceLease<S::Resource> {
        // Take the claim first, so the state can be replaced wholesale without needing a placeholder to stand in for
        // the resource while it moves.
        let lease_info = match &mut self.state {
            EntryState::Idle { claimed_by, .. } => claimed_by.take().expect("a claimed entry holds its claim"),
            _ => unreachable!("a claimed entry is idle"),
        };

        let value = match mem::replace(&mut self.state, EntryState::Leased(lease_info)) {
            EntryState::Idle { value, .. } => value,
            _ => unreachable!("a claimed entry is idle and holds its value"),
        };

        self.acquisitions += 1;

        ResourceLease {
            value: Some(
                *value
                    .downcast::<S::Resource>()
                    .expect("entry type checked when claimed"),
            ),
            registry: registry.clone(),
            key: key.clone(),
        }
    }

    /// Releases a claim without handing the resource over.
    fn release_claim(&mut self) {
        match &mut self.state {
            EntryState::Idle { claimed_by, .. } | EntryState::Discarded { claimed_by } => *claimed_by = None,
            EntryState::Creating(_) | EntryState::Leased(_) => {}
        }
    }
}

/// What an acquisition that claimed an existing entry has to do once the entry's subleases settle.
enum Claim {
    /// The resource is in the entry, waiting to be handed over.
    HandOver(Arc<SubleaseLedger>),

    /// The entry is a tombstone for a discarded resource, and a replacement has to be built in its place.
    Rebuild(Arc<SubleaseLedger>),
}

impl Claim {
    /// The ledger whose subleases have to settle before this claim can be acted on.
    fn subleases(&self) -> &SubleaseLedger {
        match self {
            Self::HandOver(subleases) | Self::Rebuild(subleases) => subleases,
        }
    }
}

#[derive(Default)]
struct RegistryState {
    entries: FastHashMap<EntryKey, Entry>,
}

impl RegistryState {
    fn snapshot(&self) -> Vec<ResourceStatus> {
        let mut statuses = self
            .entries
            .iter()
            .map(|(key, entry)| ResourceStatus {
                kind: key.kind,
                key: key.key.to_string(),
                spec: entry.spec_desc.clone(),
                state: entry.state_name(),
                owner: entry.state.holder().map(|info| info.owner.to_string()),
                acquisition_process_id: entry.state.holder().map(|info| info.acquisition_process_id.as_usize()),
                acquisitions: entry.acquisitions,
                outstanding_subleases: entry.subleases.outstanding(),
            })
            .collect::<Vec<_>>();
        statuses.sort_by(|a, b| (a.kind, &a.key).cmp(&(b.kind, &b.key)));

        statuses
    }
}

/// A registry for scarce, externally backed resources.
///
/// In many cases, data planes will have to interact with the outside world by way of exposing network endpoints, or
/// exposing files, and so on... referred to here as "resources." These resources are unique, or are conceptually meant
/// to be unique: there should be no other OS processes trying to take ownership of them, and only one part of the code
/// in the data plane should own them.
///
/// A [`ResourceRegistry`] owns those resources on behalf of the entire data plane and lends them out. A child process
/// never owns a resource, but instead holds a [`ResourceLease`]. When the lease drops -- including when the child
/// process holding it dies -- the resource returns to the registry intact and still live, ready for the next acquirer.
/// Since the registry outlives the components that use its resources, a component can be torn down and rebuilt without
/// the underlying resource being automatically released back to the operating system due to typical Rust drop
/// semantics.
///
/// # Groups
///
/// Resources are named by a [`ResourceSpecification`], which provides the blueprint for how to create a particular
/// resource, such as a network socket, when a caller attempts to acquire it. Resource specifications are generally tied
/// one-to-one with a particular type.
///
/// The specification provides both the information necessary to properly determine one unique resource from
/// another, as well as a mechanism for consistent creation of potentially complex resources, including asynchronous
/// initialization.
///
/// # Keys and conflicts
///
/// Entries are keyed by kind and key together, deliberately *not* by resource type. Two different Rust types can
/// easily describe the same scarce thing -- a connection-oriented listener and a general one over the same address --
/// and keying by type would let each of them claim it. Kind is coarse enough that such representations still collide,
/// while keeping unrelated resource families from colliding on a coincidentally equal key. A key therefore only has to
/// be unique within its own kind.
#[derive(Clone, Default)]
pub struct ResourceRegistry {
    inner: Arc<Mutex<RegistryState>>,
}

impl ResourceRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires the resource named by `spec`, creating it if it isn't registered yet.
    ///
    /// `owner` identifies the subsystem taking the lease and is recorded, alongside the current process identifier, for
    /// accounting.
    ///
    /// If the resource is already registered, the existing one is handed back rather than a new one being created. This
    /// is the mechanism by which a resource outlives the components that use it.
    ///
    /// # Errors
    ///
    /// If the resource is already leased, if the key is registered to a different type of resource, or if creation
    /// fails, an error is returned.
    pub async fn acquire<S: ResourceSpecification>(
        &self, owner: &SubsystemIdentifier, spec: S,
    ) -> Result<ResourceLease<S::Resource>, AcquireError> {
        let key = EntryKey::new(&spec);
        let lease_info = LeaseInfo::from_owner(owner);

        // Claim the resource if it's already registered.
        //
        // Otherwise, start the registration process by inserting an uninitialized entry that gives us lease ownership
        // prior to actually creating the resource and finalizing it.
        let claim = {
            let mut state = self.inner.lock().unwrap();
            match state.entries.get_mut(&key) {
                Some(entry) => Some(entry.claim::<S>(&key, &spec, lease_info.clone())?),
                None => {
                    let new_entry = Entry::new(&spec, lease_info.clone());
                    state.entries.insert(key.clone(), new_entry);
                    None
                }
            }
        };

        if let Some(claim) = claim {
            // Whichever way the claim goes, an entry that already existed has to settle its subleases first:
            // whatever the previous holder lent out is still in use, and for a subdivided resource that means the
            // underlying resource is still in use. A connectionless listener's socket is still bound and receiving
            // until the stream holding a sublease on it is dropped, so neither handing that listener over nor binding
            // a replacement for it is safe while one is outstanding.
            //
            // This resolves immediately for a resource that was never subdivided, which is most of them.
            let claim_guard = ClaimedEntryGuard::from_key(self, &key);
            claim.subleases().settled().await;
            claim_guard.disarm();

            let mut state = self.inner.lock().unwrap();
            match claim {
                Claim::HandOver(_) => {
                    let entry = state
                        .entries
                        .get_mut(&key)
                        .expect("entry was claimed above and a claimed entry is only removed by its holder");

                    let mut lease = entry.hand_over::<S>(self, &key);

                    // Clear whatever the previous holder accumulated, now that it and its subleases are all gone.
                    //
                    // Deliberately done here rather than in `hand_over`: the reset is implementor-supplied code, and
                    // two things have to be true before it runs. The lock has to be released, or a panic in it would
                    // poison the registry for every other key. And the resource has to already be owned by its lease,
                    // so that the same panic unwinds through `ResourceLease::drop` and returns the resource to the
                    // registry, still live, instead of dropping it and releasing the underlying resource.
                    drop(state);
                    S::reset(&mut lease);

                    debug!(%key, %owner, "Acquired resource.");

                    return Ok(lease);
                }
                Claim::Rebuild(_) => {
                    // The discarded resource is finally gone in full, so the tombstone has done its job. Replace it
                    // with an uninitialized entry of our own and fall through to creation, exactly as if the key had
                    // been free all along.
                    debug!(%key, "Discarded resource has fully returned. Recreating it for the next holder.");
                    state.entries.insert(key.clone(), Entry::new(&spec, lease_info.clone()));
                }
            }
        }

        // Create the resource.
        //
        // We establish a "creation guard" which is a drop guard that ensures we remove our pending entry if we fail to
        // create the resource, including if this asynchronous call is cancelled, so that we don't permanently tie up
        // the resource in an uninitialized state.
        let subleases = {
            let state = self.inner.lock().unwrap();
            let entry = state.entries.get(&key).expect("entry was just inserted");
            Subleases::from_ledger(&entry.subleases)
        };

        let claim_guard = ClaimCreationGuard::from_key(self, &key);
        let created = spec.create(subleases).await;
        claim_guard.disarm();

        let mut state = self.inner.lock().unwrap();
        match created {
            Ok(value) => {
                let entry = state
                    .entries
                    .get_mut(&key)
                    .expect("entry was inserted before creation and is only removed by this function");

                entry.acquisitions += 1;
                entry.state = EntryState::Leased(lease_info);

                debug!(%key, %owner, "Created resource.");

                Ok(ResourceLease {
                    value: Some(value),
                    registry: self.clone(),
                    key,
                })
            }
            Err(source) => {
                // Drop the claim so that a later acquire can retry.
                state.entries.remove(&key);
                Err(AcquireError::CreationFailed {
                    kind: S::KIND,
                    key: key.key,
                    source,
                })
            }
        }
    }

    /// Returns a snapshot of every registered resource, ordered by key.
    pub fn snapshot(&self) -> Vec<ResourceStatus> {
        let state = self.inner.lock().unwrap();
        state.snapshot()
    }

    /// Creates an API handler for reporting the state of all registered resources.
    pub fn api_handler(&self) -> ResourceRegistryAPIHandler {
        ResourceRegistryAPIHandler::from_registry(self.clone())
    }

    /// Creates a [`ResourceRegistryWorker`] that publishes the registry over the control plane.
    pub fn worker(&self) -> ResourceRegistryWorker {
        ResourceRegistryWorker::new(self.clone())
    }

    /// Returns a resource to the registry, marking its entry idle.
    fn return_value(&self, key: &EntryKey, value: Box<dyn Any + Send>) {
        let mut state = self.inner.lock().unwrap();
        if let Some(entry) = state.entries.get_mut(key) {
            debug!(%key, outstanding_subleases = entry.subleases.outstanding(), "Resource returned to registry.");

            // Deliberately not reset here: subleases issued by the departing holder can still be outstanding, so the
            // resource isn't finished being used yet. `Entry::hand_over` resets it once they have all come back.
            entry.state = EntryState::Idle {
                value,
                claimed_by: None,
            };
        }
    }

    /// Drops a resource instead of returning it, so that the next acquisition creates a fresh one.
    ///
    /// The resource itself is already gone by the time this runs -- [`ResourceLease::discard`] drops it -- but a
    /// subdivided resource isn't released by that alone: its subresources hold the underlying resource open, so a
    /// connectionless listener's socket stays bound until the last stream reading it is dropped. Dropping the entry
    /// now would let the next acquisition bind a replacement alongside that socket, and with `SO_REUSEPORT` the two
    /// would quietly split incoming datagrams between them. So the entry stays as a tombstone until its subleases
    /// come back, keeping the key reserved without keeping anything alive.
    fn discard_value(&self, key: &EntryKey) {
        let mut state = self.inner.lock().unwrap();
        let Some(entry) = state.entries.get_mut(key) else {
            return;
        };

        let outstanding = entry.subleases.outstanding();
        if outstanding == 0 {
            state.entries.remove(key);
            debug!(%key, "Resource discarded; it will be recreated on the next acquisition.");
        } else {
            entry.state = EntryState::Discarded { claimed_by: None };
            debug!(
                %key,
                outstanding_subleases = outstanding,
                "Resource discarded with subleases outstanding. Its key stays reserved until they are returned, \
                 after which it will be recreated on the next acquisition."
            );
        }
    }
}

/// Reported state of a single resource.
#[derive(Clone, Debug, Serialize)]
pub struct ResourceStatus {
    /// Kind of the resource.
    pub kind: ResourceKind,

    /// Key the resource is registered under, unique within its kind.
    pub key: String,

    /// Rendered specification the resource was created from.
    pub spec: String,

    /// Lifecycle state of the resource: `creating`, `leased`, `idle`, `subleased`, or `discarded`.
    ///
    /// `subleased` is idle-but-unavailable: the head lease is back, but something the holder lent out is still in
    /// use. `discarded` means the resource is gone and only its key is still reserved, for the same reason.
    pub state: &'static str,

    /// Subsystem holding the resource, if any.
    ///
    /// This is the authoritative answer to who holds the resource.
    pub owner: Option<String>,

    /// Process that acquired the resource, if any.
    ///
    /// This is the process that ran the acquisition, which is not necessarily the one using the resource now: a
    /// component acquires while it is being built, and only afterwards does it get a process of its own.
    ///
    /// Use [`owner`][Self::owner] to identify the holder.
    pub acquisition_process_id: Option<usize>,

    /// Number of times the resource has been acquired.
    pub acquisitions: u64,

    /// Number of subleases currently outstanding on the resource.
    ///
    /// Non-zero once a holder has released the resource while something it lent out is still in use. The resource
    /// isn't handed to its next acquirer until this reaches zero.
    pub outstanding_subleases: usize,
}

/// An exclusive lease on a resource.
///
/// Dereferences to the resource itself. Dropping the lease returns the resource to the registry still live, so a lease
/// is a loan, never ownership. See [`ResourceRegistry`] for the full model.
///
/// This is the *head* lease. Dropping it relinquishes the holder's claim, but doesn't end the resource's lease while
/// [`Sublease`]s issued against it are still outstanding: the registry won't hand the resource to another acquirer
/// until those come back too.
pub struct ResourceLease<R>
where
    R: Send + 'static,
{
    value: Option<R>,
    registry: ResourceRegistry,
    key: EntryKey,
}

impl<R: Send + 'static> ResourceLease<R> {
    /// Returns the kind of this resource.
    pub fn kind(&self) -> ResourceKind {
        self.key.kind
    }

    /// Returns the key this resource is registered under, unique within its kind.
    pub fn key(&self) -> &MetaString {
        &self.key.key
    }

    /// Returns the resource to the registry.
    ///
    /// Equivalent to dropping the lease; useful where the return should be obvious at the call site.
    pub fn release(self) {}

    /// Drops the resource instead of returning it, so the next acquisition creates a fresh one.
    ///
    /// Use this when the resource has hit an error it can't recover from and handing it to the next acquirer would pass
    /// the problem along.
    ///
    /// Discarding doesn't free the key any sooner than releasing would. Outstanding [`Sublease`]s are what hold a
    /// subdivided resource open, so the key stays reserved until they come back, and only then does the next
    /// acquisition build a replacement -- otherwise the replacement would exist alongside the thing being discarded.
    pub fn discard(mut self) {
        // Dropping the value here is the point: it is what releases the underlying resource.
        let _ = self.value.take();
        self.registry.discard_value(&self.key);
    }
}

impl<R: Send + 'static> Deref for ResourceLease<R> {
    type Target = R;

    fn deref(&self) -> &Self::Target {
        self.value.as_ref().expect("lease holds its value until dropped")
    }
}

impl<R: Send + 'static> DerefMut for ResourceLease<R> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.value.as_mut().expect("lease holds its value until dropped")
    }
}

impl<R: Send + 'static> Drop for ResourceLease<R> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            self.registry.return_value(&self.key, Box::new(value));
        }
    }
}

impl<R: Send + fmt::Debug + 'static> fmt::Debug for ResourceLease<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResourceLease")
            .field("key", &self.key)
            .field("value", &self.value)
            .finish()
    }
}
