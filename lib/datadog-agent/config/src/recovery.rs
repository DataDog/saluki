//! The recovery policy of a setting: what ADP does when the setting's value fails translation.

/// The action when ADP loads its local configuration, with or without a Datadog Agent to connect to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalRecovery {
    /// Stop ADP from starting.
    Reject,
    /// Let the first snapshot from the Datadog Agent decide whether the bad value matters.
    Defer,
    /// Use the schema default.
    UseSchemaDefault,
}

/// The action for the first snapshot from the Datadog Agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InitialRecovery {
    /// Stop ADP from starting.
    Reject,
    /// Use the local value if there is one, and the schema default otherwise.
    UseLocalOrDefault,
}

/// The action for an update after the first snapshot, including a snapshot that follows a reconnect.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UpdateRecovery {
    /// Drop the whole update.
    RejectUpdate,
    /// Use the local value if there is one, and the schema default otherwise.
    UseLocalOrDefault,
    /// Keep the last value that ADP accepted from the Datadog Agent.
    KeepPrevious,
}

/// One action for each context in which a setting's value can fail translation.
///
/// The schema overlay declares the policy in an entry's `recovery` field, and the build copies it to
/// [`Leaf::recovery`][crate::Leaf::recovery].
// TODO: No code acts on a policy. The configuration system rejects every translation error.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveryPolicy {
    /// The action for a load of the local configuration.
    pub local: LocalRecovery,
    /// The action for the first snapshot from the Datadog Agent.
    pub initial: InitialRecovery,
    /// The action for each later update.
    pub update: UpdateRecovery,
}

impl RecoveryPolicy {
    /// The policy of a setting that declares none: reject in every context.
    pub const REJECT: Self = Self {
        local: LocalRecovery::Reject,
        initial: InitialRecovery::Reject,
        update: UpdateRecovery::RejectUpdate,
    };
}
