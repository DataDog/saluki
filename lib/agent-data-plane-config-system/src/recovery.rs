//! Corrects configuration sources that fail translation, as each setting's [`RecoveryPolicy`] allows.
//!
//! A correction edits a source layer and nothing else. The caller then translates the corrected sources again, so the
//! translator stays the only code that writes to the typed model. A correction covers every failed setting or none:
//! a setting that its policy rejects, or that no layer holds as its own leaf, rules out the whole correction.

use agent_data_plane_config::Provenance;
use datadog_agent_config::{InitialRecovery, Leaf, LocalRecovery, RecoveryPolicy, TranslateErrors, UpdateRecovery};
use tracing::warn;

use crate::source::SourceTree;

/// Returns the recovery policy of a setting.
pub(crate) type PolicyLookup = fn(&Leaf) -> RecoveryPolicy;

/// Returns the policy that the schema overlay declares for a setting.
pub(crate) const DECLARED_POLICY: PolicyLookup = |leaf| leaf.recovery;

/// When an update from the Datadog Agent arrives, which selects the action of a setting's policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AgentContext {
    /// The first snapshot, before ADP has an accepted configuration.
    Initial,
    /// Everything after the first snapshot, including a snapshot that follows a reconnect.
    Update,
}

/// A setting whose bad value a correction replaced or deferred.
#[derive(Debug)]
pub(crate) struct RecoveredSetting {
    failure: Failure,
    /// The provenance of the bad value.
    provenance: Provenance,
    outcome: Outcome,
}

/// Every error of one setting.
#[derive(Debug)]
struct Failure {
    leaf: &'static Leaf,
    /// The list entry and the reason of the setting's first error.
    entry: Option<usize>,
    reason: &'static str,
    errors: usize,
}

/// The action that a correction applied, with the source of the value that took effect.
#[derive(Clone, Copy, Debug)]
enum Outcome {
    LocalDefer,
    LocalUseSchemaDefault,
    InitialUseLocalOrDefault(EffectiveSource),
    UpdateUseLocalOrDefault(EffectiveSource),
    UpdateKeepPrevious(EffectiveSource),
}

/// Where the value that replaces a bad value comes from.
#[derive(Clone, Copy, Debug)]
enum EffectiveSource {
    /// The last accepted Agent layer, with the provenance that the value has there.
    Previous(Provenance),
    Local,
    SchemaDefault,
}

/// The layer that supplies a setting's merged value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Layer {
    Base,
    Agent,
}

/// The local sources after a correction.
pub(crate) struct LocalCorrection {
    /// The base to merge the Agent layer over. It still holds each deferred value.
    pub(crate) base: SourceTree,
    /// The base without the deferred values, for the typed local configuration.
    pub(crate) snapshot: SourceTree,
    pub(crate) recovered: Vec<RecoveredSetting>,
}

/// Corrects the local `base`, which failed translation with `errors`.
///
/// Returns `None` if a setting rejects, or if `base` doesn't hold it as its own leaf.
pub(crate) fn correct_local(
    base: &SourceTree, errors: &TranslateErrors, policy_of: PolicyLookup,
) -> Option<LocalCorrection> {
    let mut corrected = base.clone();
    let mut snapshot = base.clone();
    let mut recovered = Vec::new();
    for failure in Failure::by_setting(errors) {
        let outcome = match policy_of(failure.leaf).local {
            LocalRecovery::Reject => return None,
            LocalRecovery::Defer => Outcome::LocalDefer,
            LocalRecovery::UseSchemaDefault => {
                corrected.remove(failure.leaf.key);
                Outcome::LocalUseSchemaDefault
            }
        };
        let (_, provenance) = snapshot.remove(failure.leaf.key)?;
        recovered.push(RecoveredSetting {
            failure,
            provenance,
            outcome,
        });
    }

    Some(LocalCorrection {
        base: corrected,
        snapshot,
        recovered,
    })
}

/// Corrects the Agent layer `tentative`, which failed translation with `errors` when merged over `base`.
///
/// `previous` is the last accepted Agent layer. Returns the corrected layer and the settings that changed in it, or
/// `None` if a setting rejects or if `tentative` didn't supply its merged value.
pub(crate) fn correct_agent_layer(
    base: &SourceTree, previous: &SourceTree, tentative: &SourceTree, errors: &TranslateErrors, context: AgentContext,
    policy_of: PolicyLookup,
) -> Option<(SourceTree, Vec<RecoveredSetting>)> {
    let mut corrected = tentative.clone();
    let mut recovered = Vec::new();
    for failure in Failure::by_setting(errors) {
        let leaf = failure.leaf;
        let policy = policy_of(leaf);
        let (outcome, keep_previous): (fn(EffectiveSource) -> Outcome, bool) = match context {
            AgentContext::Initial => match policy.initial {
                InitialRecovery::Reject => return None,
                InitialRecovery::UseLocalOrDefault => (Outcome::InitialUseLocalOrDefault, false),
            },
            AgentContext::Update => match policy.update {
                UpdateRecovery::RejectUpdate => return None,
                UpdateRecovery::UseLocalOrDefault => (Outcome::UpdateUseLocalOrDefault, false),
                UpdateRecovery::KeepPrevious => (Outcome::UpdateKeepPrevious, true),
            },
        };
        if supplier(base, tentative, leaf) != Some(Layer::Agent) {
            return None;
        }

        let (_, provenance) = corrected.remove(leaf.key)?;
        if let Some(value) = previous.value(leaf.key).filter(|_| keep_previous) {
            corrected.insert(leaf.key, value.clone(), previous.provenance(leaf));
        }
        let effective = match supplier(base, &corrected, leaf) {
            Some(Layer::Agent) => EffectiveSource::Previous(corrected.provenance(leaf)),
            Some(Layer::Base) => EffectiveSource::Local,
            None => EffectiveSource::SchemaDefault,
        };
        recovered.push(RecoveredSetting {
            failure,
            provenance,
            outcome: outcome(effective),
        });
    }

    Some((corrected, recovered))
}

/// Returns the layer that supplies the merged value of `leaf`, or `None` if neither layer holds it as its own leaf.
///
/// This follows the precedence of [`SourceTree::overlay`].
fn supplier(base: &SourceTree, agent: &SourceTree, leaf: &Leaf) -> Option<Layer> {
    let in_base = base.value(leaf.key).is_some();
    let in_agent = agent.value(leaf.key).is_some();
    if in_agent && (agent.provenance(leaf) == Provenance::Explicit || !in_base) {
        Some(Layer::Agent)
    } else {
        in_base.then_some(Layer::Base)
    }
}

impl Failure {
    /// Groups `errors` by setting, in the order in which each setting first failed.
    fn by_setting(errors: &TranslateErrors) -> Vec<Self> {
        let mut failures: Vec<Self> = Vec::new();
        for error in errors {
            match failures.iter_mut().find(|failure| failure.leaf.key == error.key()) {
                Some(failure) => failure.errors += 1,
                None => failures.push(Self {
                    leaf: error.leaf(),
                    entry: error.entry(),
                    reason: error.reason(),
                    errors: 1,
                }),
            }
        }
        failures
    }
}

impl RecoveredSetting {
    /// Logs one warning for this setting. `event` names what supplied the bad value.
    ///
    /// Call this only after ADP accepts the corrected configuration. The warning omits the bad value, because a
    /// misplaced credential can be there.
    pub(crate) fn log(&self, event: &'static str) {
        let (subject, context, action, effective) = match self.outcome {
            Outcome::LocalDefer => ("Local configuration", "local", "defer", None),
            Outcome::LocalUseSchemaDefault => (
                "Local configuration",
                "local",
                "use_schema_default",
                Some(EffectiveSource::SchemaDefault),
            ),
            Outcome::InitialUseLocalOrDefault(effective) => (
                "Initial configuration",
                "initial",
                "use_local_or_default",
                Some(effective),
            ),
            Outcome::UpdateUseLocalOrDefault(effective) => (
                "Configuration update",
                "update",
                "use_local_or_default",
                Some(effective),
            ),
            Outcome::UpdateKeepPrevious(effective) => {
                ("Configuration update", "update", "keep_previous", Some(effective))
            }
        };
        let (effective_source, retained_provenance) = match effective {
            Some(EffectiveSource::Previous(provenance)) => (Some("previous"), Some(provenance_name(provenance))),
            Some(EffectiveSource::Local) => (Some("local"), None),
            Some(EffectiveSource::SchemaDefault) => (Some("schema_default"), None),
            None => (None, None),
        };
        warn!(
            key = self.failure.leaf.key,
            entry = self.failure.entry,
            reason = self.failure.reason,
            errors = self.failure.errors,
            event,
            context,
            action,
            provenance = provenance_name(self.provenance),
            effective_source,
            retained_provenance,
            "{subject} accepted with recovery."
        );
    }
}

fn provenance_name(provenance: Provenance) -> &'static str {
    match provenance {
        Provenance::Default => "default",
        Provenance::Explicit => "explicit",
    }
}
