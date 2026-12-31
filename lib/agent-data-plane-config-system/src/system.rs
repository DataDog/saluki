//! [`ConfigurationSystem`]: the runtime configuration, translated from the raw sources and kept
//! current as the Datadog Agent streams updates.

use std::future::Future;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use agent_data_plane_config::{Provenance, SalukiConfiguration};
use datadog_agent_config::{invalid_boolean_keys, leaves, DatadogConfiguration, Leaf, TranslateErrors};
use saluki_common::sync::live::{self, Live, LivePublisher, LiveSource};
use saluki_config::dynamic::ConfigUpdate;
use serde::Deserialize;
use serde_json::Value;
use snafu::Snafu;
use tokio::sync::{mpsc, Mutex};
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::deferred_warnings::{self, DeferredWarning};
use crate::recovery::{self, AgentContext, PolicyLookup, RecoveredSetting};
use crate::saluki_only::SalukiOnly;
use crate::source::SourceTree;
use crate::translators::DatadogTranslator;

// Timeout for waiting for the initial configuration snapshot from the Datadog Agent.
//
// This is separately from any timeout related to _connected_ to the Datadog Agent and establishing the configuration
// update stream in the first place.
const INITIAL_CONFIG_SNAPSHOT_TIMEOUT_SECS: u64 = 15;
const INITIAL_CONFIG_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(INITIAL_CONFIG_SNAPSHOT_TIMEOUT_SECS);

/// An error building the translated configuration from the merged sources.
#[derive(Debug, Snafu)]
pub enum Error {
    /// A source model could not be deserialized from the merged configuration value.
    #[snafu(context(false), display("{source}"))]
    Deserialize {
        /// The underlying deserialization error.
        source: serde_json::Error,
    },

    /// The Datadog Agent closed the configuration stream before sending the initial snapshot.
    #[snafu(display("configuration stream closed before the initial snapshot"))]
    StreamClosed,

    /// The Datadog Agent configuration stream closed after the initial snapshot, so no further
    /// configuration updates can be applied.
    #[snafu(display("configuration stream closed; no further configuration updates can be applied"))]
    UpdateStreamClosed,

    /// Timed out waiting for the initial snapshot from the Datadog Agent configuration stream.
    #[snafu(display("timed out waiting for the initial snapshot ({INITIAL_CONFIG_SNAPSHOT_TIMEOUT_SECS} seconds)"))]
    SnapshotTimeOut,

    /// The typed base could not be built from the file and environment.
    #[snafu(display("failed to build the configuration base: {message}"))]
    Base {
        /// What went wrong reading the file, parsing YAML, or decoding an environment variable.
        message: String,
    },

    /// Translating the sources into the model failed on one or more keys.
    #[snafu(display("{source}"))]
    Translate {
        /// Every translation error recorded.
        source: TranslateErrors,
    },

    /// The fully merged configuration resolved no usable Datadog API key.
    #[snafu(display(
        "no Datadog API key is configured: set `api_key` in the Datadog Agent's configuration, or \
         `DD_API_KEY` in the environment. Every payload is authenticated with this key, so nothing can \
         be submitted without one"
    ))]
    MissingApiKey,
}

type Result<T> = std::result::Result<T, Error>;

/// The runtime configuration, translated from the merged sources and kept current.
///
/// The configuration system is the single owner of the Datadog Agent's `ConfigUpdate` stream. It
/// folds each update onto the local source base and builds the typed [`SalukiConfiguration`] from
/// the result. Readers load a whole, self-consistent version with no lock, while the update task
/// publishes each accepted version.
pub struct ConfigurationSystem {
    current: LiveSource<SalukiConfiguration>,
    // Retained for by-key readers that need source values and provenance. The update task holds the write lock
    // until it has also published the typed configuration. Loading each separately can still return different versions.
    sources: Arc<RwLock<Arc<SourceTree>>>,
}

impl ConfigurationSystem {
    /// Connected authority: takes ownership of the Datadog Agent's config stream and builds the typed
    /// model from the stream folded onto the local `base` (file + environment).
    ///
    /// Blocks for the first authoritative snapshot and is the startup gate: a snapshot that never
    /// arrives, cannot be deserialized, or fails translation aborts the boot. A translation failure is
    /// first corrected if `policy_of` allows it for every setting that failed (see [`evaluate`]).
    ///
    /// Returns the system together with the [`ConfigurationUpdates`] that apply each later update.
    /// No update after the first snapshot is applied until the caller runs them.
    ///
    /// # Errors
    ///
    /// Returns an error if the stream closes before the first snapshot, or the initial configuration
    /// cannot be deserialized or translated.
    pub(crate) async fn connected(
        mut agent_rx: mpsc::Receiver<ConfigUpdate>, base: SourceTree, policy_of: PolicyLookup,
    ) -> Result<(Self, ConfigurationUpdates)> {
        // The first stream message is the authoritative initial snapshot. There is no timeout on this
        // wait by design: if the Datadog Agent never sends the snapshot, startup blocks here forever.
        saluki_antithesis::reachable!("config readiness wait entered");
        let first = match timeout(INITIAL_CONFIG_SNAPSHOT_TIMEOUT, agent_rx.recv()).await {
            Ok(None) => {
                saluki_antithesis::unreachable!("config stream closed before the initial snapshot");
                return Err(Error::StreamClosed);
            }
            Ok(Some(first)) => first,
            Err(_) => return Err(Error::SnapshotTimeOut),
        };
        saluki_antithesis::sometimes!(true, "config readiness signal received");

        // Startup has no accepted configuration to keep, so a rejection is fatal.
        let Evaluation {
            tentative: agent,
            merged,
            stages,
            recovered,
        } = evaluate(&base, &SourceTree::empty(), &first, AgentContext::Initial, policy_of);
        let config = stages.into_authoritative()?;
        recovered.iter().for_each(|setting| setting.log(event_name(&first)));

        let (publisher, current) = live::channel(config);
        let sources = Arc::new(RwLock::new(Arc::new(merged)));

        let updates = ConfigurationUpdates {
            state: Arc::new(Mutex::new(UpdateState {
                agent_rx,
                base,
                agent,
                publisher,
                sources: Arc::clone(&sources),
                policy_of,
            })),
        };

        Ok((Self { current, sources }, updates))
    }

    /// Installs a static configuration without an update task.
    ///
    /// Live views are fixed because nothing publishes an update.
    pub(crate) fn standalone(config: SalukiConfiguration, sources: SourceTree) -> Self {
        Self {
            current: LiveSource::fixed(config),
            sources: Arc::new(RwLock::new(Arc::new(sources))),
        }
    }

    /// Returns a live view of the given projection of the current configuration. Narrow further with
    /// [`Live::project`].
    ///
    /// Without updates from a configuration producer, as in standalone mode, the view is fixed (see
    /// [`Live::is_fixed`]).
    pub fn live<T>(&self, project: impl for<'a> Fn(&'a SalukiConfiguration) -> &'a T + Send + Sync + 'static) -> Live<T>
    where
        T: Clone + PartialEq + 'static,
    {
        self.current.live(project)
    }

    /// Loads the current translated configuration.
    ///
    /// The returned `Arc` keeps that version available even after a later update.
    pub fn config(&self) -> Arc<SalukiConfiguration> {
        self.current.load()
    }

    /// Returns a read-only handle to the current configuration for readers that load it
    /// independently.
    pub fn current_handle(&self) -> LiveSource<SalukiConfiguration> {
        self.current.clone()
    }

    /// Returns a callback that reads the current merged sources as JSON.
    ///
    /// This is the raw source view: the values every input supplied, untranslated, including keys the
    /// typed model does not carry. It reflects only updates the typed path accepted. Each call reads
    /// the sources separately from [`config`](Self::config), so the two can observe different versions.
    pub fn raw_snapshot(&self) -> Arc<dyn Fn() -> Value + Send + Sync> {
        let sources = Arc::clone(&self.sources);
        Arc::new(move || load_sources(&sources).to_value())
    }

    /// Loads the merged sources the current configuration was translated from.
    pub(crate) fn sources(&self) -> Arc<SourceTree> {
        load_sources(&self.sources)
    }
}

fn load_sources(sources: &RwLock<Arc<SourceTree>>) -> Arc<SourceTree> {
    Arc::clone(&sources.read().unwrap_or_else(PoisonError::into_inner))
}

/// Applies each configuration update from the Datadog Agent after the initial snapshot.
///
/// [`LoadedConfiguration::run`][crate::LoadedConfiguration::run] returns this once the system holds
/// the initial snapshot. No later update is applied until the caller calls [`run`][Self::run].
/// Until then, updates stay queued in the Agent configuration stream.
#[must_use = "configuration updates from the Datadog Agent are never applied unless the updates are run"]
pub struct ConfigurationUpdates {
    state: Arc<Mutex<UpdateState>>,
}

impl ConfigurationUpdates {
    /// Applies each update from the Datadog Agent until the configuration stream closes.
    ///
    /// Each call continues from where the previous call stopped, because the stream and the
    /// accepted configuration persist between calls. Thus, a caller can run this again after a call
    /// fails or panics. If a call panicked while it applied an update, that update is lost.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UpdateStreamClosed`] when the configuration stream closes. The stream does
    /// not reopen, so each later call fails in the same way at once.
    pub fn run(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        let state = Arc::clone(&self.state);
        async move {
            // A panic does not poison this lock, so a later call takes over the state as the panic left it.
            let mut state = state.lock_owned().await;
            state.apply_updates().await
        }
    }
}

/// The state that [`ConfigurationUpdates`] keeps between runs.
struct UpdateState {
    agent_rx: mpsc::Receiver<ConfigUpdate>,
    base: SourceTree,
    // The accumulated Agent layer of the last accepted update.
    agent: SourceTree,
    publisher: LivePublisher<SalukiConfiguration>,
    sources: Arc<RwLock<Arc<SourceTree>>>,
    policy_of: PolicyLookup,
}

impl UpdateState {
    /// Validates each update from the Datadog Agent config stream against the typed model and commits
    /// it on success. Ends when the stream closes.
    ///
    /// Each update is processed individually (no burst collapse) so a rejection can be attributed to
    /// the exact update that caused it. Updates are infrequent, so re-translating per update is cheap.
    async fn apply_updates(&mut self) -> Result<()> {
        while let Some(update) = self.agent_rx.recv().await {
            // Validate-then-commit: fold onto a tentative copy of the Agent layer and drive the typed
            // model from it. Only a fully successful update advances the committed layer, so a rejected
            // value never lingers to re-poison a later merge.
            let Evaluation {
                tentative,
                merged,
                stages,
                recovered,
            } = evaluate(&self.base, &self.agent, &update, AgentContext::Update, self.policy_of);
            match stages.into_authoritative() {
                Ok(config) => {
                    self.agent = tentative;
                    {
                        let mut sources = self.sources.write().unwrap_or_else(PoisonError::into_inner);
                        *sources = Arc::new(merged);
                        self.publisher.publish(config);
                    }
                    recovered.iter().for_each(|setting| setting.log(event_name(&update)));
                    debug!("Applied configuration update.");
                }
                Err(e) => warn!(
                    context = "update",
                    event = event_name(&update),
                    error = %e,
                    "Rejected configuration update; keeping the last-known-good typed configuration."
                ),
            }
        }

        Err(Error::UpdateStreamClosed)
    }
}

/// Returns the name of the kind of `update`, for a log field.
fn event_name(update: &ConfigUpdate) -> &'static str {
    match update {
        ConfigUpdate::Snapshot(_) => "snapshot",
        ConfigUpdate::Partial(_) => "partial",
    }
}

/// What folding one update onto the Agent layer produced, before a caller decides whether to commit it.
pub(crate) struct Evaluation {
    /// The Agent layer with the update folded in, and corrected if a recovery succeeded. The caller
    /// adopts it as the new Agent layer only if it accepts the update, so a rejected value never lingers
    /// to affect a later merge.
    pub(crate) tentative: SourceTree,

    /// The local base overlaid with `tentative`, with former names resolved (see
    /// [`overlay_agent_layer`]): the sources every later stage reads.
    pub(crate) merged: SourceTree,

    /// How far `merged` got through deserialization, translation, and validation.
    pub(crate) stages: Stages,

    /// Each setting that a correction replaced, for the caller to log once it accepts the update. Empty unless
    /// the corrected sources translate.
    pub(crate) recovered: Vec<RecoveredSetting>,
}

/// The result of each stage that turns merged sources into a runnable configuration.
///
/// The stages run in order and each runs only if the previous one succeeded, so at most one of them
/// failed.
pub(crate) enum Stages {
    /// The merged value could not be deserialized into the source models, so nothing was translated.
    Undeserializable(Error),

    /// The sources deserialized, but translation recorded an error on one or more keys.
    Untranslatable {
        /// Every translation error recorded.
        errors: TranslateErrors,
    },

    /// The sources deserialized and translated; `validation` says whether the process can run on the
    /// result.
    Translated {
        /// The translated configuration.
        config: Box<SalukiConfiguration>,
        /// The result of [`validate`] on `config`.
        validation: Result<()>,
    },
}

impl Stages {
    /// Returns the configuration if every stage succeeded, or the error of the stage that failed.
    ///
    /// # Errors
    ///
    /// Returns the deserialization error, [`Error::Translate`], or the validation error.
    pub(crate) fn into_authoritative(self) -> Result<SalukiConfiguration> {
        match self {
            Self::Undeserializable(error) => Err(error),
            Self::Untranslatable { errors, .. } => Err(Error::Translate { source: errors }),
            Self::Translated { config, validation, .. } => validation.map(|()| *config),
        }
    }
}

/// Folds `update` onto a tentative copy of the Agent layer `previous`, resolves its former names,
/// overlays the result on `base`, and runs each stage on the merged sources.
///
/// If translation fails and `policy_of` allows it for every setting that failed, this corrects the
/// tentative layer and runs the stages once more. If they fail again, the update stays rejected with the
/// errors of both passes.
///
/// Leaves `previous` untouched: committing the tentative layer is the caller's decision.
pub(crate) fn evaluate(
    base: &SourceTree, previous: &SourceTree, update: &ConfigUpdate, context: AgentContext, policy_of: PolicyLookup,
) -> Evaluation {
    let mut tentative = previous.clone();
    fold(&mut tentative, update);
    let merged = overlay_agent_layer(base, &tentative);
    // A second pass repeats the warnings of the first one, so they are logged only if no second pass runs.
    let (stages, warnings) = deferred_warnings::capture(|| run_stages(&merged));

    let correction = match &stages {
        // An older Agent can supply these settings under either name, so the value to replace is ambiguous.
        Stages::Untranslatable { errors } if !errors.into_iter().any(|e| has_streamed_former_name(e.leaf())) => {
            recovery::correct_agent_layer(base, previous, &tentative, errors, context, policy_of)
        }
        _ => None,
    };
    let (mut errors, corrected, recovered) = match (stages, correction) {
        (Stages::Untranslatable { errors }, Some((corrected, recovered))) => (errors, corrected, recovered),
        (stages, _) => {
            warnings.iter().for_each(DeferredWarning::log);
            return Evaluation {
                tentative,
                merged,
                stages,
                recovered: Vec::new(),
            };
        }
    };

    let corrected_merged = overlay_agent_layer(base, &corrected);
    let (stages, warnings) = deferred_warnings::capture(|| run_stages(&corrected_merged));
    match stages {
        stages @ Stages::Translated { .. } => {
            // A warning can say that a fallback took effect, which is wrong if validation rejects the result.
            if matches!(&stages, Stages::Translated { validation: Ok(()), .. }) {
                warnings.iter().for_each(DeferredWarning::log);
            }
            return Evaluation {
                tentative: corrected,
                merged: corrected_merged,
                stages,
                recovered,
            };
        }
        Stages::Untranslatable { errors: second } => errors.append_new(second),
        // The first errors are the ones to fix, and a deserialization error can contain a value.
        Stages::Undeserializable(_) => {}
    }
    Evaluation {
        tentative,
        merged,
        stages: Stages::Untranslatable { errors },
        recovered: Vec::new(),
    }
}

/// Deserializes, translates, and validates merged sources, stopping at the first stage that fails.
fn run_stages(merged: &SourceTree) -> Stages {
    match deserialize_sources(&merged.to_value()) {
        Err(error) => Stages::Undeserializable(error),
        Ok(sources) => match translate(&sources.datadog, &sources.saluki, merged) {
            (_, Some(errors)) => Stages::Untranslatable { errors },
            (config, None) => {
                let validation = validate(&config);
                Stages::Translated {
                    config: Box::new(config),
                    validation,
                }
            }
        },
    }
}

/// Folds one update into the accumulating Agent layer.
///
/// `Snapshot` replaces the layer; `Partial` applies one (possibly dotted) key.
///
/// Each setting's provenance is retained, which is what lets a later update that demotes a value to
/// an Agent default stop shadowing the local value it had been overriding.
pub(crate) fn fold(agent: &mut SourceTree, update: &ConfigUpdate) {
    match update {
        ConfigUpdate::Snapshot(settings) => *agent = SourceTree::from_settings(settings),
        ConfigUpdate::Partial(setting) => agent.set(setting),
    }
}

/// Settings that an Agent that predates the rename (before 7.87) streams under a former name too,
/// as a key of its own: each setting's leaf and its former name.
const STREAMED_FORMER_NAMES: [(&Leaf, &str); 2] = [
    (&leaves::METRIC_FILTERLIST, "statsd_metric_blocklist"),
    (
        &leaves::METRIC_FILTERLIST_MATCH_PREFIX,
        "statsd_metric_blocklist_match_prefix",
    ),
];

/// Returns `true` if an older Agent can stream the setting of `leaf` under a former name too.
fn has_streamed_former_name(leaf: &Leaf) -> bool {
    STREAMED_FORMER_NAMES.iter().any(|(current, _)| current.key == leaf.key)
}

/// Overlays the Agent layer `agent` on `base`, resolving the former names an Agent that predates
/// the rename (before 7.87) streams.
///
/// The winning list brings its own match prefix. If the Agent supplies a list explicitly, its
/// match prefix replaces the local one, even if the Agent merely defaulted it. Otherwise the local
/// list wins and keeps the local match prefix, even if the Agent set one explicitly. A match prefix
/// must not cross over to the other list: the local loader moves a former name onto the current
/// one, which the Agent does not.
fn overlay_agent_layer(base: &SourceTree, agent: &SourceTree) -> SourceTree {
    let Some(resolved) = resolve_streamed_former_names(agent) else {
        return base.overlay(agent);
    };

    let mut merged = base.overlay(&resolved);
    let [(filterlist, _), (match_prefix, _)] = STREAMED_FORMER_NAMES;
    let winner = if resolved.provenance(filterlist) == Provenance::Explicit {
        &resolved
    } else {
        base
    };
    match winner.value(match_prefix.key) {
        Some(value) => merged.insert(match_prefix.key, value.clone(), winner.provenance(match_prefix)),
        None => {
            merged.remove(match_prefix.key);
        }
    }

    merged
}

/// Resolves the former names in the Agent layer `agent` as that Agent's filter list does, and
/// removes them.
///
/// If `metric_filterlist` is empty, the former pair replaces the current pair, each with its value
/// and provenance; a former name the layer lacks removes its current name. An explicit empty
/// `metric_filterlist` still clears, though: the resolved list stays explicit, taking the former
/// list's value if the layer has one and staying empty otherwise, so a local list cannot shadow it.
/// If `metric_filterlist` is not empty, the current pair stands. Resolving the accumulated layer on
/// each update keeps partial updates to any of the four names correct. Returns `None` for a layer
/// without former names.
fn resolve_streamed_former_names(agent: &SourceTree) -> Option<SourceTree> {
    if STREAMED_FORMER_NAMES
        .iter()
        .all(|(_, former)| agent.value(former).is_none())
    {
        return None;
    }

    let mut resolved = agent.clone();
    let formers = STREAMED_FORMER_NAMES.map(|(current, former)| (current, resolved.remove(former)));
    let [(filterlist, _), _] = STREAMED_FORMER_NAMES;
    let filterlist_is_empty = match resolved.value(filterlist.key) {
        None | Some(Value::Null) => true,
        Some(Value::Array(names)) => names.is_empty(),
        Some(Value::String(names)) => names.split_whitespace().next().is_none(),
        Some(_) => false,
    };
    if filterlist_is_empty {
        let clears = resolved.provenance(filterlist) == Provenance::Explicit;
        for (current, former) in formers {
            let clearing_list = clears && current.key == filterlist.key;
            match former {
                Some((value, _)) if clearing_list => resolved.insert(current.key, value, Provenance::Explicit),
                Some((value, provenance)) => resolved.insert(current.key, value, provenance),
                None if clearing_list => {}
                None => {
                    resolved.remove(current.key);
                }
            }
        }
    }

    Some(resolved)
}

/// Deserializes and translates merged source values, rejecting partially translated configuration.
///
/// # Errors
///
/// Returns an error if either source model cannot be deserialized or any key fails translation.
pub(crate) fn translate_strict(merged: &SourceTree) -> Result<SalukiConfiguration> {
    let Sources { datadog, saluki } = deserialize_sources(&merged.to_value())?;
    let (config, errors) = translate(&datadog, &saluki, merged);
    if let Some(errors) = errors {
        return Err(Error::Translate { source: errors });
    }
    Ok(config)
}

/// Translates merged sources that are authoritative for the running process, rejecting a
/// configuration ADP cannot run on.
///
/// This is the verdict [`evaluate`] gives the update loop, applied to already merged sources.
///
/// # Errors
///
/// Returns an error if translation fails, or if the translated configuration fails validation.
#[cfg(test)]
pub(crate) fn translate_authoritative(merged: &SourceTree) -> Result<SalukiConfiguration> {
    run_stages(merged).into_authoritative()
}

/// Checks the invariants a configuration must satisfy for this process to do useful work.
///
/// Translation alone cannot make these checks. It converts one key at a time and every schema key
/// has a default, so a setting the operator never supplied is indistinguishable from one they did
/// until the whole merged configuration is in hand.
///
/// Apply this only to an authoritative configuration. The local snapshot
/// [`LoadedConfiguration::load`][crate::LoadedConfiguration::load] produces is incomplete by design:
/// under the Datadog Agent the API key arrives over the configuration stream, so a local-only
/// snapshot legitimately has none, and CLI subcommands read that snapshot without ever submitting a
/// payload.
///
/// # Errors
///
/// Returns [`Error::MissingApiKey`] if no usable API key resolved. Every payload ADP submits is
/// authenticated with this key, so an empty one turns each flush into a rejected request that the
/// forwarder then retries. Failing here names the cause once instead of leaving an operator to infer
/// it from a stream of authentication failures.
pub(crate) fn validate(config: &SalukiConfiguration) -> Result<()> {
    // A blank key is as unusable as an absent one, and a padded key is a typo we should name rather
    // than send.
    if config.shared.endpoints.api_key.trim().is_empty() {
        return Err(Error::MissingApiKey);
    }

    Ok(())
}

// TODO: A map/array-valued schema leaf is replaced wholesale when any source (file, environment, or
// the Agent config stream) supplies it. Verify this is the intended semantic for the remote Agent
// config stream: ADP is that stream's first consumer, so the correct behavior for a stream update to
// a map-shaped setting may not have been defined yet.

/// The sources deserialized from the merged configuration value, separated by source authority.
pub(crate) struct Sources {
    /// The Datadog schema source.
    pub(crate) datadog: DatadogConfiguration,
    /// The Saluki-only source.
    pub(crate) saluki: SalukiOnly,
}

/// Deserializes both source models from the merged configuration value.
///
/// The source models use ordinary serde-compatible field types, so deserializing from
/// `serde_json::Value` preserves the values. Both read the canonical nested shape: the local base
/// is built that way by the schema-driven environment readers, and the Datadog Agent's stream
/// delivers dotted keys that are nested on arrival.
fn deserialize_sources(merged: &Value) -> Result<Sources> {
    let saluki = SalukiOnly::deserialize(merged)?;
    let datadog = DatadogConfiguration::deserialize(merged)?;
    warn_invalid_booleans(merged);
    Ok(Sources { datadog, saluki })
}

/// Logs a warning for each Datadog setting whose invalid boolean string reads as `false`.
///
/// The warning omits the value, because a misplaced credential can be there.
fn warn_invalid_booleans(merged: &Value) {
    for key in invalid_boolean_keys(merged) {
        warn!(
            config_key = key,
            "Invalid boolean string. Reading this setting as false, as the Datadog Agent does. Use true or false."
        );
    }
}

/// Translates the Datadog and Saluki-only sources into one [`SalukiConfiguration`], returning every
/// error recorded while converting an individual Datadog value.
///
/// The Datadog `drive` feeds every supported key to a `DatadogTranslator`; a value that cannot be
/// converted leaves its field at the model default and records an error. The Saluki-only values
/// then seed their disjoint destinations, which cannot fail. The returned configuration is always
/// complete: every valid value is present, and every invalid one holds its default.
///
/// `sources` is the same merged layer the models were deserialized from. The translator consults it
/// for provenance, which a deserialized source model cannot supply: a schema key with a default is
/// always present, so its value alone cannot say whether an input set it explicitly.
fn translate(
    datadog: &DatadogConfiguration, saluki: &SalukiOnly, sources: &SourceTree,
) -> (SalukiConfiguration, Option<TranslateErrors>) {
    let (mut config, errors) = DatadogTranslator::new(datadog, sources).translate();
    saluki.seed(&mut config);
    (config, errors)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashMap, HashSet};
    use std::sync::Arc;
    use std::time::Duration;

    use agent_data_plane_config::domains::dogstatsd::{MetricFilter, MetricPrefixRule, OriginTagCardinality};
    use agent_data_plane_config::shared::V3SeriesMode;
    use agent_data_plane_config::Provenance;
    use agent_data_plane_config::SalukiConfiguration;
    use datadog_agent_config::classifier::Pipeline;
    use datadog_agent_config::{
        apply_datadog_env_vars, leaves, DatadogConfiguration, InitialRecovery, LeafValue, LocalRecovery,
        RecoveryPolicy, UpdateRecovery, LEAVES,
    };
    use futures::{FutureExt as _, StreamExt as _};
    use saluki_config::dynamic::{ConfigSetting, ConfigUpdate, Provenance as StreamProvenance};
    use saluki_error::GenericError;
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    use super::{
        evaluate, overlay_agent_layer, resolve_streamed_former_names, translate, translate_authoritative,
        translate_strict, ConfigurationSystem, ConfigurationUpdates, Error, SalukiOnly, SourceTree, Stages,
        STREAMED_FORMER_NAMES,
    };
    use crate::compatibility::log_capture::{self, CapturedEvent};
    use crate::datadog_yaml;
    use crate::recovery::{AgentContext, PolicyLookup, DECLARED_POLICY};

    /// API key the connected-system fixture puts in the local base.
    ///
    /// An authoritative configuration must resolve one (see [`super::validate`]), and putting it in
    /// the base rather than in a streamed snapshot keeps it in place across the snapshot replacements
    /// these tests exercise.
    const TEST_API_KEY: &str = "test-api-key";

    /// Builds a standalone system whose authority is the local sources.
    ///
    /// Translates without validating so a test can state only the setting it is exercising. The
    /// production standalone path validates; `loaded.rs` covers that.
    fn standalone_system(file: Value) -> Result<ConfigurationSystem, Error> {
        let base = SourceTree::all_explicit(file);
        let config = translate_strict(&base)?;
        Ok(ConfigurationSystem::standalone(config, base))
    }

    /// Builds a connected system whose base is `base` and whose authority is the returned Agent
    /// stream. The initial (empty) snapshot is queued before the system blocks on it, so the caller
    /// gets back a stream ready for `Partial`/`Snapshot` updates.
    ///
    /// `base` is given an [`api_key`][TEST_API_KEY] unless it states its own, so a caller varying
    /// some unrelated setting need not restate what validation requires.
    async fn connected_system(mut base: Value) -> (ConfigurationSystem, mpsc::Sender<ConfigUpdate>) {
        let (agent_tx, agent_rx) = mpsc::channel(100);
        agent_tx.send(ConfigUpdate::snapshot([])).await.unwrap();
        if let Some(base) = base.as_object_mut() {
            base.entry("api_key").or_insert(json!(TEST_API_KEY));
        }
        let base = SourceTree::all_explicit(base);
        let (system, updates) = ConfigurationSystem::connected(agent_rx, base, DECLARED_POLICY)
            .await
            .expect("system builds");
        tokio::spawn(updates.run());
        (system, agent_tx)
    }

    /// Polls the current configuration until `predicate` holds, failing if it never does.
    async fn await_config(system: &ConfigurationSystem, what: &str, predicate: impl Fn(&SalukiConfiguration) -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !predicate(&system.config()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[tokio::test]
    async fn startup_current_reflects_translation() {
        let system = standalone_system(json!({ "log_level": "warn", "dogstatsd_port": 9125 })).expect("system builds");
        let config = system.config();

        assert_eq!(config.control.logging.level, "warn");
        assert_eq!(config.domains.dogstatsd.listeners.port, 9125);
    }

    #[test]
    fn invalid_boolean_environment_input_boots_and_keeps_the_raw_source() {
        let system = standalone_system_with_env(json!({ "logs_enabled": true }), &[("DD_LOGS_ENABLED", "yes")])
            .expect("invalid Datadog boolean environment input boots");
        assert!(!system.config().control.logs_enabled);
        assert_eq!(system.sources().to_value().get("logs_enabled"), Some(&json!("yes")));
    }

    #[test]
    fn invalid_boolean_warnings_name_the_key_and_omit_the_value() {
        let sources = SourceTree::all_explicit(json!({
            "logs_enabled": "secret-api-key",
            "log_to_console": "true",
            "data_plane": { "otlp": { "enabled": "" } },
        }));

        let (result, events) = log_capture::capture(|| translate_strict(&sources));

        result.expect("invalid boolean strings translate");
        let warnings: Vec<_> = events
            .iter()
            .filter(|event| event.level == tracing::Level::WARN)
            .collect();
        let keys: Vec<_> = warnings
            .iter()
            .map(|event| event.fields["config_key"].as_str())
            .collect();
        assert_eq!(keys, ["data_plane.otlp.enabled", "logs_enabled"]);
        for value in warnings.iter().flat_map(|event| event.fields.values()) {
            assert!(!value.contains("secret-api-key"), "{value}");
        }
    }

    #[tokio::test]
    async fn invalid_boolean_stream_values_boot_and_replace_a_previously_true_value() {
        let (agent_tx, agent_rx) = mpsc::channel(10);
        agent_tx
            .send(ConfigUpdate::snapshot([
                ConfigSetting::explicit("api_key", json!(TEST_API_KEY)),
                ConfigSetting::explicit("logs_enabled", json!("yes")),
            ]))
            .await
            .unwrap();
        let (system, updates) = ConfigurationSystem::connected(agent_rx, SourceTree::empty(), DECLARED_POLICY)
            .await
            .expect("an invalid boolean string in the initial snapshot boots");
        assert!(!system.config().control.logs_enabled);
        assert_eq!(system.sources().to_value().get("logs_enabled"), Some(&json!("yes")));
        let task = tokio::spawn(updates.run());

        for (value, expected) in [(json!(true), true), (json!("on"), false)] {
            agent_tx
                .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                    "logs_enabled",
                    value.clone(),
                )))
                .await
                .unwrap();
            await_config(&system, "the boolean update to take effect", |config| {
                config.control.logs_enabled == expected
            })
            .await;
            assert_eq!(system.config().control.logs_enabled, expected);
            assert_eq!(system.sources().to_value().get("logs_enabled"), Some(&value));
        }
        drop(agent_tx);
        assert!(matches!(task.await.unwrap(), Err(Error::UpdateStreamClosed)));
    }

    #[test]
    fn boolean_use_v3_api_series_enabled_is_normalized() {
        let sources = SourceTree::all_explicit(json!({
            "use_v3_api": {
                "series": {
                    "enabled": true
                }
            }
        }));

        let config = translate_strict(&sources).expect("a boolean V3 series mode should translate");

        assert_eq!(config.shared.metrics_encoding.v3_series_mode, V3SeriesMode::Enabled);
    }

    #[test]
    fn compound_v3_series_endpoint_modes_are_rejected_at_startup() {
        for mode in [json!(["true"]), json!({ "enabled": true })] {
            let sources = SourceTree::all_explicit(json!({
                "use_v3_api": { "series": { "endpoints": { "https://app.datadoghq.com": mode } } }
            }));

            assert!(translate_strict(&sources).is_err());
        }
    }

    #[tokio::test]
    async fn malformed_v3_endpoint_update_keeps_last_known_good_and_recovers() {
        let (system, agent_tx) = connected_system(json!({
            "dogstatsd_port": 9125,
            "use_v3_api": { "series": { "endpoints": { "https://app.datadoghq.com": true } } }
        }))
        .await;

        agent_tx
            .send(ConfigUpdate::snapshot([
                ConfigSetting::explicit("dogstatsd_port", json!(9999)),
                ConfigSetting::explicit(
                    "use_v3_api.series.endpoints",
                    json!({ "https://app.datadoghq.com": ["false"] }),
                ),
            ]))
            .await
            .unwrap();
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "log_level",
                json!("error"),
            )))
            .await
            .unwrap();
        await_config(&system, "the update following the rejected snapshot", |config| {
            config.control.logging.level == "error"
        })
        .await;

        assert_eq!(system.config().domains.dogstatsd.listeners.port, 9125);
        assert_eq!(
            system.config().shared.metrics_encoding.v3_series_endpoint_modes["https://app.datadoghq.com"],
            V3SeriesMode::Enabled
        );

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "use_v3_api.series.endpoints",
                json!({ "https://app.datadoghq.com": false }),
            )))
            .await
            .unwrap();
        await_config(&system, "the corrected endpoint mode", |config| {
            config.shared.metrics_encoding.v3_series_endpoint_modes["https://app.datadoghq.com"]
                == V3SeriesMode::Disabled
        })
        .await;
    }

    // Regression: the Agent streams `DD_ADDITIONAL_ENDPOINTS` as the raw JSON string it stores, and the
    // map deserializer rejected it, so the startup gate failed and ADP restarted in a loop.
    #[tokio::test]
    async fn connected_startup_accepts_json_encoded_map_settings() {
        let (agent_tx, agent_rx) = mpsc::channel(1);
        agent_tx
            .send(ConfigUpdate::snapshot([
                ConfigSetting::explicit(
                    "additional_endpoints",
                    json!(r#"{"https://app.datadoghq.com": ["second-org-key"]}"#),
                ),
                ConfigSetting::explicit(
                    "use_v3_api.series.endpoints",
                    json!(r#"{"https://app.datadoghq.com": "true"}"#),
                ),
            ]))
            .await
            .unwrap();
        let base = SourceTree::all_explicit(json!({ "api_key": TEST_API_KEY }));

        // The updates only include later updates. This test does not need them, so it never runs them.
        let (system, _updates) = ConfigurationSystem::connected(agent_rx, base, DECLARED_POLICY)
            .await
            .expect("startup accepts the streamed JSON strings");

        let config = system.config();
        assert_eq!(
            config.shared.endpoints.additional_endpoints["https://app.datadoghq.com"],
            ["second-org-key"]
        );
        assert_eq!(
            config.shared.metrics_encoding.v3_series_endpoint_modes["https://app.datadoghq.com"],
            V3SeriesMode::Enabled
        );
    }

    // The Agent streams `null` for an empty list, including one produced by ordinary loading, such as
    // `histogram_aggregates: []` in YAML. Its accessors read the null as empty, so startup must too.
    #[tokio::test]
    async fn connected_startup_reads_null_collections_as_empty() {
        let (agent_tx, agent_rx) = mpsc::channel(1);
        agent_tx
            .send(ConfigUpdate::snapshot([
                ConfigSetting::explicit("histogram_aggregates", Value::Null),
                ConfigSetting::explicit("proxy.no_proxy", Value::Null),
                ConfigSetting::explicit("additional_endpoints", Value::Null),
            ]))
            .await
            .unwrap();
        let base = SourceTree::all_explicit(json!({ "api_key": TEST_API_KEY }));

        let (system, _updates) = ConfigurationSystem::connected(agent_rx, base, DECLARED_POLICY)
            .await
            .expect("startup accepts streamed null collections");

        let config = system.config();
        assert!(config.shared.metrics_encoding.histogram.aggregates.is_empty());
        assert!(config.shared.endpoints.proxy.no_proxy.is_empty());
        assert!(config.shared.endpoints.additional_endpoints.is_empty());
    }

    // Regression: the Agent streams `DD_APM_ANALYZED_SPANS` as the raw JSON string it stores, and the
    // map deserializers rejected it, so the startup gate failed and ADP restarted in a loop.
    #[tokio::test]
    async fn connected_startup_accepts_json_encoded_event_extraction_settings() {
        let (agent_tx, agent_rx) = mpsc::channel(1);
        agent_tx
            .send(ConfigUpdate::snapshot([
                ConfigSetting::explicit(
                    "apm_config.analyzed_spans",
                    json!(r#"{"test-service|operation": 0.75}"#),
                ),
                ConfigSetting::explicit(
                    "apm_config.analyzed_rate_by_service",
                    json!(r#"{"legacy-service": 0.5}"#),
                ),
            ]))
            .await
            .unwrap();
        let base = SourceTree::all_explicit(json!({ "api_key": TEST_API_KEY }));

        // The updates only include later updates. This test does not need them, so it never runs them.
        let (system, _updates) = ConfigurationSystem::connected(agent_rx, base, DECLARED_POLICY)
            .await
            .expect("startup accepts the streamed JSON strings");

        let config = system.config();
        assert_eq!(
            config.domains.traces.analyzed_spans_by_service["test-service"]["operation"],
            0.75
        );
        assert_eq!(config.domains.traces.analyzed_rate_by_service["legacy-service"], 0.5);
    }

    #[tokio::test]
    async fn null_update_clears_a_collection_rather_than_restoring_its_default() {
        let (system, agent_tx) = connected_system(json!({
            "additional_endpoints": { "https://app.datadoghq.com": ["second-org-key"] },
            "histogram_aggregates": ["max"]
        }))
        .await;
        assert!(!system.config().shared.endpoints.additional_endpoints.is_empty());

        for key in ["additional_endpoints", "histogram_aggregates"] {
            agent_tx
                .send(ConfigUpdate::Partial(ConfigSetting::explicit(key, Value::Null)))
                .await
                .unwrap();
        }
        await_config(&system, "the cleared collections", |config| {
            config.shared.endpoints.additional_endpoints.is_empty()
                && config.shared.metrics_encoding.histogram.aggregates.is_empty()
        })
        .await;
    }

    #[tokio::test]
    async fn connected_stream_translates_metrics_v3_routing_configuration() {
        let (system, agent_tx) = connected_system(json!({
            "data_plane": {
                "metrics": {
                    "v3": {
                        "series": {
                            "enabled": true
                        }
                    }
                }
            }
        }))
        .await;

        assert_eq!(
            system.config().shared.metrics_encoding.v3_series_mode,
            V3SeriesMode::DatadogOnly
        );

        agent_tx
            .send(ConfigUpdate::snapshot([
                ConfigSetting::explicit("serializer_compressor_kind", json!("zstd")),
                ConfigSetting::explicit("serializer_experimental_use_v3_api.compression_level", json!(7)),
                ConfigSetting::explicit("use_v2_api.series", json!(false)),
                ConfigSetting::explicit("use_v3_api.series.enabled", json!("false")),
                // The Agent sends an object-valued setting whole, and these entry keys contain dots.
                ConfigSetting::explicit(
                    "use_v3_api.series.endpoints",
                    json!({ "https://app.datadoghq.com": "true" }),
                ),
                ConfigSetting::explicit("observability_pipelines_worker.metrics.enabled", json!(true)),
                ConfigSetting::explicit(
                    "observability_pipelines_worker.metrics.url",
                    json!("https://opw.example.com"),
                ),
                ConfigSetting::explicit("observability_pipelines_worker.metrics.use_v3_api.series", json!(true)),
            ]))
            .await
            .unwrap();

        await_config(&system, "the streamed metrics V3 routing configuration", |config| {
            config.shared.metrics_encoding.v3_series_mode == V3SeriesMode::Disabled
                && config
                    .shared
                    .metrics_encoding
                    .v3_series_endpoint_modes
                    .get("https://app.datadoghq.com")
                    == Some(&V3SeriesMode::Enabled)
        })
        .await;

        let config = system.config();
        let metrics = &config.shared.metrics_encoding;
        assert!(!metrics.use_v2_series_api);
        assert_eq!(metrics.v3_api.compression_level, 7);
        let opw = &config.shared.endpoints.opw_intake;
        assert!(opw.enabled);
        assert_eq!(opw.url, "https://opw.example.com");
        assert!(opw.use_v3_series);
    }

    #[tokio::test]
    async fn raw_snapshot_reflects_streamed_updates() {
        let (system, agent_tx) = connected_system(json!({})).await;
        let snapshot = system.raw_snapshot();
        let cloned = Arc::clone(&snapshot);

        assert_eq!(snapshot().pointer("/dogstatsd_port"), None);

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "dogstatsd_port",
                json!(9125),
            )))
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while cloned().pointer("/dogstatsd_port") != Some(&json!(9125)) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for the raw snapshot to reflect the update");
    }

    #[tokio::test]
    async fn raw_snapshot_keeps_keys_the_typed_model_does_not_carry() {
        // The raw view is for diagnosing a configuration, so it must show the unsupported keys an
        // input supplied. They are pruned from the typed model by construction, which is why the view
        // reads the sources rather than the model.
        let (system, agent_tx) = connected_system(json!({ "dogstatsd_stats_buffer": 42 })).await;
        let snapshot = system.raw_snapshot();

        assert_eq!(snapshot().pointer("/dogstatsd_stats_buffer"), Some(&json!(42)));

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "config_id",
                json!("abc"),
            )))
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while snapshot().pointer("/config_id") != Some(&json!("abc")) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for the streamed unsupported key");
    }

    #[tokio::test]
    async fn nested_datadog_key_reaches_the_model() {
        // Sources deliver the Agent's canonical nested shape, which is what the Datadog
        // deserializer reads. A string list supplied as one space-separated string (the form an
        // environment variable carries) is still split on whitespace at the leaf.
        let system = standalone_system(json!({
            "autoscaling": {
                "failover": {
                    "enabled": true,
                    "metrics": "container.memory.usage container.cpu.usage",
                }
            }
        }))
        .expect("system builds");
        let config = system.config();

        assert!(config.shared.autoscaling_failover.enabled);
        assert_eq!(
            config.shared.autoscaling_failover.metrics,
            vec!["container.memory.usage".to_string(), "container.cpu.usage".to_string()]
        );
    }

    #[tokio::test]
    async fn unset_autoscaling_failover_keeps_its_schema_defaults() {
        // Nothing is set here, so both fields must come back as the schema defaults; the component
        // layer no longer supplies fallbacks of its own.
        let system = standalone_system(json!({})).expect("system builds");
        let config = system.config();

        assert!(!config.shared.autoscaling_failover.enabled);
        assert_eq!(
            config.shared.autoscaling_failover.metrics,
            vec!["container.memory.usage".to_string(), "container.cpu.usage".to_string()]
        );
    }

    #[tokio::test]
    async fn nested_saluki_only_key_seeds_the_model() {
        let system = standalone_system(json!({ "data_plane": { "standalone_mode": true } })).expect("system builds");

        assert!(system.config().control.standalone_mode);
    }

    #[tokio::test]
    async fn a_defaulted_agent_idle_pool_size_falls_back_to_forwarder_num_workers() {
        const IDLE_POOL: &str = "data_plane.forwarder.max_idle_connections_per_host";
        let (system, agent_tx) = connected_system(json!({})).await;

        // The Agent streams its schema default for the idle pool size. ADP ignores it, so
        // `forwarder_num_workers` sizes the pool.
        agent_tx
            .send(ConfigUpdate::snapshot([
                ConfigSetting::new(IDLE_POOL, json!(1), StreamProvenance::Default),
                ConfigSetting::explicit("forwarder_num_workers", json!(4)),
            ]))
            .await
            .unwrap();
        await_config(&system, "the snapshot to take effect", |c| {
            c.shared.endpoints.forwarder.num_workers == 4
        })
        .await;

        let forwarder = system.config().shared.endpoints.forwarder.clone();
        assert_eq!(forwarder.max_idle_connections_per_host, None);
        assert_eq!(forwarder.effective_max_idle_connections_per_host(), 4);

        // An explicit value of the same number sizes the pool.
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(IDLE_POOL, json!(1))))
            .await
            .unwrap();
        await_config(&system, "the explicit idle pool size to take effect", |c| {
            c.shared.endpoints.forwarder.max_idle_connections_per_host == Some(1)
        })
        .await;
        assert_eq!(
            system
                .config()
                .shared
                .endpoints
                .forwarder
                .effective_max_idle_connections_per_host(),
            1
        );
    }

    #[test]
    fn standalone_reads_the_idle_pool_size_from_file_and_environment() {
        let file = json!({
            "data_plane": { "forwarder": { "max_idle_connections_per_host": 7 } },
            "forwarder_num_workers": 4,
        });
        let from_file = standalone_system(file.clone()).expect("file config translates");
        let from_env =
            standalone_system_with_env(file, &[("DD_DATA_PLANE_FORWARDER_MAX_IDLE_CONNECTIONS_PER_HOST", "0")])
                .expect("environment config translates");

        for (system, expected) in [(from_file, 7), (from_env, 0)] {
            assert_eq!(
                system
                    .config()
                    .shared
                    .endpoints
                    .forwarder
                    .effective_max_idle_connections_per_host(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn experimental_metric_allowlists_reach_the_model_from_file_and_environment() {
        let policies = json!({
            "https://primary.example.com": ["allowed.metric"],
            "https://secondary.example.com": []
        });
        let prefixes = json!({ "https://primary.example.com": ["billing."] });
        let cases = [
            (
                "file",
                standalone_system(json!({
                    "experimental": {
                        "metrics_endpoint_routing": {
                            "metric_allowlist": policies.clone(),
                            "metric_prefix_allowlist": prefixes.clone()
                        }
                    }
                })),
            ),
            (
                "environment",
                standalone_system_with_env(
                    json!({}),
                    &[
                        (
                            "DD_EXPERIMENTAL_METRICS_ENDPOINT_ROUTING_METRIC_ALLOWLIST",
                            &policies.to_string(),
                        ),
                        (
                            "DD_EXPERIMENTAL_METRICS_ENDPOINT_ROUTING_METRIC_PREFIX_ALLOWLIST",
                            &prefixes.to_string(),
                        ),
                    ],
                ),
            ),
        ];
        for (source, system) in cases {
            let system = system.unwrap_or_else(|error| panic!("{source} boots: {error}"));
            let routing = &system.config().domains.metrics_endpoint_routing;
            assert_eq!(
                serde_json::to_value(&routing.metric_allowlists).unwrap(),
                policies,
                "{source}"
            );
            assert_eq!(
                serde_json::to_value(&routing.metric_prefix_allowlists).unwrap(),
                prefixes,
                "{source}"
            );
        }
    }

    #[tokio::test]
    async fn empty_experimental_sections_preserve_default_routing() {
        for source in [
            json!({}),
            json!({ "experimental": {} }),
            json!({ "experimental": { "metrics_endpoint_routing": {} } }),
            json!({ "experimental": { "metrics_endpoint_routing": { "metric_allowlist": {} } } }),
            json!({ "experimental": { "metrics_endpoint_routing": { "metric_prefix_allowlist": {} } } }),
        ] {
            let system = standalone_system(source).expect("system builds");
            assert!(system
                .config()
                .domains
                .metrics_endpoint_routing
                .metric_allowlists
                .is_empty());
            assert!(system
                .config()
                .domains
                .metrics_endpoint_routing
                .metric_prefix_allowlists
                .is_empty());
        }
    }

    #[tokio::test]
    async fn a_flattened_spelling_of_a_nested_key_is_not_read() {
        // Nothing translates `autoscaling_failover_enabled` into the nested slot: resolving an
        // environment variable to its canonical path is the environment readers' job, and they do it
        // before a value ever reaches this point. A flattened key arriving from any other source is
        // simply not a key the model knows.
        let system = standalone_system(json!({ "autoscaling_failover_enabled": true })).expect("system builds");

        assert!(!system.config().shared.autoscaling_failover.enabled);
    }

    #[test]
    fn zero_otlp_trace_interner_size_is_rejected() {
        // Component builders used to discover this after translation. Reject zero before publishing
        // an invalid typed model.
        let sources = SourceTree::all_explicit(json!({ "otlp_config": { "traces": { "string_interner_size": 0 } } }));
        let error = translate_strict(&sources).expect_err("zero trace interner size should fail translation");

        assert!(matches!(error, Error::Deserialize { .. }));
        assert!(error.to_string().contains("value of bytes must be greater than zero"));
    }

    #[test]
    fn oversized_otlp_trace_interner_size_is_rejected() {
        let sources =
            SourceTree::all_explicit(json!({ "otlp_config": { "traces": { "string_interner_size": "2GiB" } } }));
        let error = translate_strict(&sources).expect_err("oversized trace interner should fail translation");

        assert!(matches!(error, Error::Deserialize { .. }));
        assert!(error.to_string().contains("must not exceed 1073741824 bytes"));
    }

    #[test]
    fn positive_otlp_trace_interner_size_is_accepted() {
        let sources =
            SourceTree::all_explicit(json!({ "otlp_config": { "traces": { "string_interner_size": "512KiB" } } }));
        let config = translate_strict(&sources).expect("positive trace interner size should translate");

        assert_eq!(config.domains.otlp.traces.string_interner_size.get(), 512 * 1024);
    }

    #[test]
    fn otlp_receiver_endpoints_come_from_the_schema_keys() {
        let endpoints = |sources: Value| {
            let config =
                translate_strict(&SourceTree::all_explicit(sources)).expect("OTLP receiver endpoints should translate");
            (
                config.domains.otlp.receiver.grpc.endpoint,
                config.domains.otlp.receiver.http.endpoint,
            )
        };
        let protocols = |grpc: &str, http: &str| {
            json!({ "otlp_config": { "receiver": { "protocols": {
                "grpc": { "endpoint": grpc },
                "http": { "endpoint": http },
            } } } })
        };

        // The schema defaults apply when nothing sets an endpoint.
        let (grpc, http) = endpoints(json!({}));
        assert_eq!((grpc.as_str(), http.as_str()), ("localhost:4317", "localhost:4318"));

        let (grpc, http) = endpoints(protocols("0.0.0.0:5317", "0.0.0.0:5318"));
        assert_eq!((grpc.as_str(), http.as_str()), ("0.0.0.0:5317", "0.0.0.0:5318"));

        // An empty endpoint stays empty, which disables its protocol.
        let (grpc, http) = endpoints(protocols("", "0.0.0.0:5318"));
        assert_eq!((grpc.as_str(), http.as_str()), ("", "0.0.0.0:5318"));
    }

    #[test]
    fn an_empty_otlp_endpoint_from_the_agent_stream_disables_its_protocol_only_when_explicit() {
        const GRPC: &str = "otlp_config.receiver.protocols.grpc.endpoint";
        const HTTP: &str = "otlp_config.receiver.protocols.http.endpoint";

        let endpoints = |local: Value, stream: Vec<ConfigSetting>| {
            let base = SourceTree::all_explicit(local);
            let evaluation = evaluate(
                &base,
                &SourceTree::empty(),
                &ConfigUpdate::snapshot(stream),
                AgentContext::Initial,
                DECLARED_POLICY,
            );
            let config = evaluation
                .stages
                .into_authoritative()
                .expect("the OTLP receiver endpoints should be accepted");
            (
                config.domains.otlp.receiver.grpc.endpoint,
                config.domains.otlp.receiver.http.endpoint,
            )
        };
        let local = json!({
            "api_key": TEST_API_KEY,
            "otlp_config": { "receiver": { "protocols": {
                "grpc": { "endpoint": "0.0.0.0:5317" },
                "http": { "endpoint": "0.0.0.0:5318" },
            } } },
        });

        // An empty endpoint the Agent configured stays empty, which disables its protocol, whatever the
        // local value is.
        let (grpc, http) = endpoints(local.clone(), vec![ConfigSetting::explicit(GRPC, json!(""))]);
        assert_eq!((grpc.as_str(), http.as_str()), ("", "0.0.0.0:5318"));

        // A value the Agent merely defaulted carries no intent, so the local value wins. This holds for an
        // empty default too.
        let (grpc, http) = endpoints(
            local,
            vec![
                ConfigSetting::new(GRPC, json!("localhost:4317"), StreamProvenance::Default),
                ConfigSetting::new(HTTP, json!(""), StreamProvenance::Default),
            ],
        );
        assert_eq!((grpc.as_str(), http.as_str()), ("0.0.0.0:5317", "0.0.0.0:5318"));

        // Without an endpoint in either source, the schema defaults apply.
        let (grpc, http) = endpoints(json!({ "api_key": TEST_API_KEY }), Vec::new());
        assert_eq!((grpc.as_str(), http.as_str()), ("localhost:4317", "localhost:4318"));
    }

    #[test]
    fn invalid_metric_tag_value_allowlist_is_rejected_before_publication() {
        let sources = SourceTree::all_explicit(json!({
            "metric_tag_value_allowlist": [
                { "metric_prefix": "requests.", "tag_name": "customer_id" },
                { "metric_prefix": "requests.api.", "tag_name": "customer_id" }
            ]
        }));
        let error = translate_strict(&sources).expect_err("overlapping allow-list prefixes should fail translation");

        assert!(matches!(error, Error::Deserialize { .. }));
        assert!(error.to_string().contains("overlapping metric prefixes"));
    }

    #[tokio::test]
    async fn standalone_loads_numeric_byte_size() {
        // A byte-size setting documented as accepting a bare integer (`10485760`) rather than a
        // string (`"10MB"`) must not abort the strict startup gate. The typed model normalizes it,
        // and the translator resolves it to the same byte count.
        let system =
            standalone_system(json!({ "dogstatsd_log_file_max_size": 10485760 })).expect("numeric byte size boots");

        assert_eq!(system.config().domains.dogstatsd.debug_log.log_file_max_size, 10485760);
    }

    /// Builds a standalone system from a configuration file value overlaid with environment variables.
    ///
    /// Applies the production environment reader to an explicit variable list instead of the process
    /// environment, so the test needs no environment mutation.
    fn standalone_system_with_env(mut file: Value, env: &[(&str, &str)]) -> Result<ConfigurationSystem, Error> {
        let vars = env.iter().map(|(name, value)| (name.to_string(), value.to_string()));
        apply_datadog_env_vars(&mut file, vars, true).expect("environment decodes");
        standalone_system(file)
    }

    #[tokio::test]
    async fn standalone_reads_log_file_max_size_from_numbers_strings_and_environment() {
        // A YAML integer reaches the translator as its decimal string, a string keeps the Agent's unit
        // grammar, and an environment variable arrives as the raw string. All three must land in the
        // typed model as an explicit value.
        let cases = [
            (
                "number",
                standalone_system(json!({ "log_file_max_size": 10_485_760 })),
                10_485_760,
            ),
            (
                "string",
                standalone_system(json!({ "log_file_max_size": "10MB" })),
                10_485_760,
            ),
            (
                "environment",
                standalone_system_with_env(json!({}), &[("DD_LOG_FILE_MAX_SIZE", "0x10KB")]),
                16_384,
            ),
        ];
        for (source, system, expected) in cases {
            let system = system.unwrap_or_else(|error| panic!("{source} boots: {error}"));
            let file_max_size = &system.config().control.logging.file_max_size;
            assert!(file_max_size.is_explicit(), "{source}");
            assert_eq!(file_max_size.value, expected, "{source}");
        }

        // An environment variable overrides the file value, as it does for every other key.
        let system = standalone_system_with_env(
            json!({ "dogstatsd_log_file_max_size": "1KB" }),
            &[("DD_DOGSTATSD_LOG_FILE_MAX_SIZE", "5KB")],
        )
        .expect("environment size boots");
        assert_eq!(system.config().domains.dogstatsd.debug_log.log_file_max_size, 5_120);
    }

    #[test]
    fn a_configuration_without_an_api_key_is_rejected() {
        // Nothing ADP submits is accepted without a key, so the authoritative gate names the cause
        // rather than letting every flush fail authentication. Translation alone accepts this: the
        // schema default for `api_key` is the empty string, so nothing is missing to translate.
        let sources = SourceTree::all_explicit(json!({}));
        translate_strict(&sources).expect("an absent API key still translates");

        let error = translate_authoritative(&sources).expect_err("an absent API key should fail the gate");

        assert!(matches!(error, Error::MissingApiKey));
        assert!(error.to_string().contains("api_key"));
    }

    #[test]
    fn a_blank_api_key_is_rejected() {
        // An explicitly blank key is as unusable as an absent one, and whitespace is a typo worth
        // reporting rather than submitting.
        for key in ["", "   ", "\t\n"] {
            let sources = SourceTree::all_explicit(json!({ "api_key": key }));

            assert!(
                matches!(translate_authoritative(&sources), Err(Error::MissingApiKey)),
                "{key:?} should not count as an API key"
            );
        }

        let sources = SourceTree::all_explicit(json!({ "api_key": TEST_API_KEY }));
        assert_eq!(
            TEST_API_KEY,
            translate_authoritative(&sources)
                .expect("a real key passes the gate")
                .shared
                .endpoints
                .api_key
        );
    }

    #[tokio::test]
    async fn an_update_that_blanks_the_api_key_is_rejected_keeping_last_known_good() {
        // Validation covers runtime updates too: an update that leaves the process unable to submit
        // anything is rejected like any other invalid one, and the working key stays in place.
        let (system, agent_tx) = connected_system(json!({ "log_level": "warn" })).await;
        assert_eq!(TEST_API_KEY, system.config().shared.endpoints.api_key);

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit("api_key", json!(""))))
            .await
            .unwrap();
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "log_level",
                json!("error"),
            )))
            .await
            .unwrap();

        await_config(&system, "the later valid update to take effect", |c| {
            c.control.logging.level == "error"
        })
        .await;
        assert_eq!(TEST_API_KEY, system.config().shared.endpoints.api_key);
    }

    #[tokio::test]
    async fn standalone_loads_scalars_written_in_any_form_the_agent_casts() {
        // The Agent reads a setting by casting whatever its configuration holds to the accessor's
        // type, so a boolean written where the schema declares a string, or a quoted integer, is a
        // configuration it accepts. Each must reach the typed model instead of aborting the strict
        // startup gate.
        let system = standalone_system(json!({
            "use_v3_api": { "series": { "enabled": true } },
            "dogstatsd_port": "8126",
        }))
        .expect("scalars in Agent-castable forms boot");

        assert_eq!(
            system.config().shared.metrics_encoding.v3_series_mode,
            V3SeriesMode::Enabled
        );
        assert_eq!(system.config().domains.dogstatsd.listeners.port, 8126);
    }

    #[tokio::test]
    async fn translation_invalid_update_is_rejected_keeping_last_known_good() {
        let (system, agent_tx) = connected_system(json!({ "log_level": "warn", "dogstatsd_port": 9125 })).await;
        assert_eq!(system.config().domains.dogstatsd.listeners.port, 9125);

        // Send a translation-invalid update, then a valid update to a different field. Updates are
        // processed in order, so once the second is observed the first has already been handled.
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "dogstatsd_port",
                json!(-1),
            )))
            .await
            .unwrap();
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "log_level",
                json!("error"),
            )))
            .await
            .unwrap();

        await_config(&system, "the later valid update to take effect", |c| {
            c.control.logging.level == "error"
        })
        .await;
        // The invalid update was rejected whole: the field keeps its last-known-good value rather
        // than falling back to a default, and the later valid update still applied.
        assert_eq!(system.config().domains.dogstatsd.listeners.port, 9125);
    }

    /// Digits that every value in [`bad_snapshots`] contains, however it is printed.
    const MARKER: &str = "8675309";

    /// Returns snapshots that together give a bad value to every setting that can fail translation.
    ///
    /// Each snapshot sets every supported setting, so a setting that starts to reject values is covered too.
    fn bad_snapshots() -> Vec<Vec<ConfigSetting>> {
        let text = format!("secret-{MARKER}");
        let object = json!({ "name": [text], "prefix": [text], "tags": text });
        // An integer is below zero, or above the range of `u32`. A float is not representable as a duration.
        [json!(-8_675_309), json!(8_675_309_000_000_i64)]
            .into_iter()
            .map(|integer| {
                let defaults = DatadogConfiguration::default();
                LEAVES
                    .iter()
                    .filter_map(|leaf| {
                        let value = match (leaf.get)(&defaults) {
                            // `true` enables the logs agent, without which the processing rules aren't read.
                            LeafValue::Bool(_) => json!(true),
                            LeafValue::I64(_) | LeafValue::OptionI64(_) => integer.clone(),
                            LeafValue::F64(_) => json!(8_675_309e100),
                            LeafValue::Str(_) | LeafValue::OptionStr(_) => json!(text),
                            LeafValue::StringList(_) => json!([text]),
                            LeafValue::Json(_) | LeafValue::JsonList(_) => json!([text, object]),
                            LeafValue::JsonMapList(_) => json!([object]),
                            _ => return None,
                        };
                        Some(ConfigSetting::explicit(leaf.key, value))
                    })
                    .chain([ConfigSetting::explicit("api_key", json!(TEST_API_KEY))])
                    .collect()
            })
            .collect()
    }

    /// Asserts that `text` doesn't contain the digits of a value from [`bad_snapshots`].
    #[track_caller]
    fn assert_omits_marker(text: &str) {
        let digits: String = text.chars().filter(char::is_ascii_digit).collect();
        assert!(!digits.contains(MARKER), "{text}");
    }

    #[test]
    fn no_translation_error_or_rejection_warning_contains_the_bad_value() {
        let mut failed = BTreeSet::new();
        for settings in bad_snapshots() {
            let update = ConfigUpdate::snapshot(settings);
            let evaluation = evaluate(
                &SourceTree::empty(),
                &SourceTree::empty(),
                &update,
                AgentContext::Initial,
                DECLARED_POLICY,
            );
            let errors = match evaluation.stages {
                Stages::Untranslatable { errors } => errors,
                Stages::Undeserializable(error) => panic!("the snapshot should deserialize: {error}"),
                Stages::Translated { .. } => panic!("the snapshot should fail translation"),
            };
            for error in &errors {
                assert_omits_marker(&error.to_string());
                failed.insert(error.key());
            }

            let warnings = rejection_warnings(update);
            assert_eq!(warnings.len(), 1);
            let warning = &warnings[0];
            assert_eq!(warning["context"], "update");
            assert_eq!(warning["event"], "snapshot");
            assert_eq!(warning["error"], errors.to_string());
            for value in warning.values() {
                assert_omits_marker(value);
            }
        }
        assert_eq!(
            failed.len(),
            42,
            "the number of settings that can fail translation changed: {failed:#?}"
        );
    }

    #[test]
    fn a_rejected_partial_update_logs_one_warning_with_its_event() {
        let warnings = rejection_warnings(ConfigUpdate::Partial(ConfigSetting::explicit(
            "dogstatsd_port",
            json!(-8_675_309),
        )));

        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0]["context"], "update");
        assert_eq!(warnings[0]["event"], "partial");
        assert_eq!(
            warnings[0]["error"],
            "1 config translation error(s):\n  - error translating config key `dogstatsd_port`, port must be \
             between 0 and 65535"
        );
    }

    /// Returns the fields of each rejection warning that the update task logs for `update`.
    fn rejection_warnings(update: ConfigUpdate) -> Vec<HashMap<String, String>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("the runtime builds");
        let (_, events) = log_capture::capture(|| {
            runtime.block_on(async {
                let (agent_tx, agent_rx) = mpsc::channel(2);
                agent_tx.send(ConfigUpdate::snapshot([])).await.unwrap();
                agent_tx.send(update).await.unwrap();
                drop(agent_tx);
                let base = SourceTree::all_explicit(json!({ "api_key": TEST_API_KEY }));
                let (_system, updates) = ConfigurationSystem::connected(agent_rx, base, DECLARED_POLICY)
                    .await
                    .expect("system builds");
                assert!(matches!(updates.run().await, Err(Error::UpdateStreamClosed)));
            })
        });
        events
            .into_iter()
            .filter(|event| event.fields["message"].starts_with("Rejected configuration update"))
            .map(|event| event.fields)
            .collect()
    }

    #[tokio::test]
    async fn a_startup_failure_printed_with_its_source_chain_omits_the_bad_value() {
        // `main` returns the startup failure as a `GenericError`, which Rust prints with `{:?}`: the error, and then
        // each error in its source chain.
        let settings = bad_snapshots().remove(0);
        let (agent_tx, agent_rx) = mpsc::channel(1);
        agent_tx.send(ConfigUpdate::snapshot(settings)).await.unwrap();

        let Err(error) = ConfigurationSystem::connected(agent_rx, SourceTree::empty(), DECLARED_POLICY).await else {
            panic!("the bad snapshot should fail startup");
        };

        let error = GenericError::from(error);
        let printed = format!("{error:?}");
        assert!(
            printed.contains("`log_file_max_size`, expected a size, such as `10MB`"),
            "{printed}"
        );
        assert!(printed.contains("Caused by:"), "{printed}");
        assert!(!printed.contains(MARKER), "{printed}");
    }

    #[tokio::test]
    async fn invalid_metric_tag_value_allowlist_update_keeps_last_known_good() {
        let initial_allowlist = json!([{
            "metric_prefix": "requests.",
            "tag_name": "customer_id",
            "values": ["customer-1"]
        }]);
        let (system, agent_tx) = connected_system(json!({
            "log_level": "warn",
            "metric_tag_value_allowlist": initial_allowlist
        }))
        .await;

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "metric_tag_value_allowlist",
                json!([
                    { "metric_prefix": "requests.", "tag_name": "customer_id" },
                    { "metric_prefix": "requests.api.", "tag_name": "customer_id" }
                ]),
            )))
            .await
            .unwrap();
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "log_level",
                json!("error"),
            )))
            .await
            .unwrap();

        await_config(&system, "the later valid update to take effect", |config| {
            config.control.logging.level == "error"
        })
        .await;
        let config = system.config();
        assert_eq!(config.domains.dogstatsd.tag_value_allowlist.len(), 1);
        assert_eq!(
            config.domains.dogstatsd.tag_value_allowlist[0].metric_prefix,
            "requests."
        );
        assert_eq!(config.domains.dogstatsd.tag_value_allowlist[0].values, ["customer-1"]);
    }

    #[tokio::test]
    async fn converges_to_latest_value_under_burst() {
        let (system, agent_tx) = connected_system(json!({ "log_level": "info" })).await;

        let burst = [
            "warn", "error", "debug", "trace", "info", "warn", "error", "debug", "trace", "info", "warn", "error",
            "debug", "trace", "info", "warn", "error", "debug", "trace",
        ];
        for (i, level) in burst.iter().enumerate() {
            agent_tx
                .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                    "log_level",
                    json!(level),
                )))
                .await
                .unwrap();
            // Interleave a translation-invalid update mid-burst, then correct it. The invalid value
            // is rejected whole (last-known-good retained) rather than wedging the task, so the
            // baseline keeps converging on the latest valid value regardless of the transient bad one.
            if i == burst.len() / 2 {
                agent_tx
                    .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                        "dogstatsd_port",
                        json!(-1),
                    )))
                    .await
                    .unwrap();
                agent_tx
                    .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                        "dogstatsd_port",
                        json!(9125),
                    )))
                    .await
                    .unwrap();
            }
        }
        let final_level = "error";
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "log_level",
                json!(final_level),
            )))
            .await
            .unwrap();

        await_config(
            &system,
            "the current configuration to converge to the final value",
            |c| c.control.logging.level == final_level,
        )
        .await;
        assert_eq!(system.config().control.logging.level, final_level);
    }

    // Issue #1965: the Core Agent streams every setting it knows about, including the ones nobody
    // configured, so its schema defaults must not overwrite the local file.
    #[tokio::test]
    async fn a_defaulted_agent_value_does_not_erase_a_local_one() {
        let (system, agent_tx) = connected_system(json!({ "dd_url": "https://vector.example.com" })).await;

        agent_tx
            .send(ConfigUpdate::snapshot([ConfigSetting::new(
                "dd_url",
                json!("https://app.datadoghq.com"),
                StreamProvenance::Default,
            )]))
            .await
            .unwrap();
        // A later unrelated update is observable, so once it lands the snapshot above has been handled.
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "log_level",
                json!("error"),
            )))
            .await
            .unwrap();
        await_config(&system, "the trailing update to take effect", |c| {
            c.control.logging.level == "error"
        })
        .await;

        let dd_url = &system.config().shared.endpoints.dd_url;
        assert!(dd_url.is_explicit());
        assert_eq!(dd_url.value, "https://vector.example.com");
    }

    #[tokio::test]
    async fn demoting_an_agent_value_to_a_default_reveals_the_local_value() {
        let (system, agent_tx) = connected_system(json!({ "dd_url": "https://vector.example.com" })).await;

        // The Agent takes over the setting.
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "dd_url",
                json!("https://app.datadoghq.eu"),
            )))
            .await
            .unwrap();
        await_config(&system, "the Agent override to take effect", |c| {
            c.shared.endpoints.dd_url.value == "https://app.datadoghq.eu"
        })
        .await;

        // The operator removes it from the Agent's configuration, so the Agent now reports its own
        // default. The Agent layer must stop shadowing the local value rather than pinning the value
        // it last held.
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::new(
                "dd_url",
                json!("https://app.datadoghq.com"),
                StreamProvenance::Default,
            )))
            .await
            .unwrap();

        await_config(&system, "the local value to be revealed again", |c| {
            c.shared.endpoints.dd_url.value == "https://vector.example.com"
        })
        .await;
        assert!(system.config().shared.endpoints.dd_url.is_explicit());
    }

    #[tokio::test]
    async fn the_retained_sources_follow_accepted_updates_only() {
        // The retained sources are the by-key view of the same configuration `current` holds, so an
        // update the typed path rejected must not appear in them. `check_compatibility` is the reader
        // that shows it: it classifies keys the typed model does not carry.
        let (system, agent_tx) = connected_system(json!({})).await;
        let otlp_pipeline = HashSet::from([Pipeline::Otlp]);
        system
            .check_compatibility(&otlp_pipeline)
            .expect("nothing unsupported is set yet");

        // The port fails translation, so the whole snapshot is rejected and the unsupported
        // key it also carries never reaches the sources.
        agent_tx
            .send(ConfigUpdate::snapshot([
                ConfigSetting::explicit("otlp_config.receiver.protocols.http.tls.min_version", json!("1.3")),
                ConfigSetting::explicit("dogstatsd_port", json!(-1)),
            ]))
            .await
            .unwrap();
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "log_level",
                json!("error"),
            )))
            .await
            .unwrap();
        await_config(&system, "the update following the rejected snapshot", |config| {
            config.control.logging.level == "error"
        })
        .await;
        system
            .check_compatibility(&otlp_pipeline)
            .expect("a rejected update does not reach the sources");

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "otlp_config.receiver.protocols.http.tls.min_version",
                json!("1.3"),
            )))
            .await
            .unwrap();
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "log_level",
                json!("warn"),
            )))
            .await
            .unwrap();
        await_config(&system, "the accepted unsupported key", |config| {
            config.control.logging.level == "warn"
        })
        .await;
        system
            .check_compatibility(&otlp_pipeline)
            .expect_err("an accepted update reaches the sources");
    }

    #[tokio::test]
    async fn a_snapshot_replaces_the_agent_layer() {
        let (system, agent_tx) = connected_system(json!({})).await;

        agent_tx
            .send(ConfigUpdate::snapshot([ConfigSetting::explicit(
                "dogstatsd_port",
                json!(9125),
            )]))
            .await
            .unwrap();
        await_config(&system, "the first snapshot to take effect", |c| {
            c.domains.dogstatsd.listeners.port == 9125
        })
        .await;

        // A snapshot is the producer's complete state, so a setting it omits is no longer set and the
        // port returns to the schema default rather than lingering at 9125.
        agent_tx
            .send(ConfigUpdate::snapshot([ConfigSetting::explicit(
                "log_level",
                json!("error"),
            )]))
            .await
            .unwrap();

        await_config(&system, "the replacing snapshot to take effect", |c| {
            c.control.logging.level == "error"
        })
        .await;
        assert_eq!(system.config().domains.dogstatsd.listeners.port, 8125);
    }

    #[tokio::test]
    async fn a_live_view_wakes_when_only_provenance_changes() {
        let (system, agent_tx) = connected_system(json!({})).await;
        let mut dd_url = system.live(|c| &c.shared.endpoints.dd_url);
        // Nothing has set the URL, so it is the schema default the Agent supplies.
        assert_eq!(dd_url.provenance, Provenance::Default);
        assert_eq!(dd_url.value, "https://app.datadoghq.com");

        // The same URL, now deliberately chosen. The value is unchanged, so only provenance can carry
        // the fact that it became an override.
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "dd_url",
                json!("https://app.datadoghq.com"),
            )))
            .await
            .unwrap();

        let updated = tokio::time::timeout(Duration::from_secs(2), dd_url.changed())
            .await
            .expect("the view observes a provenance-only change");
        assert_eq!(updated.provenance, Provenance::Explicit);
        assert_eq!(updated.value, "https://app.datadoghq.com");
    }

    #[tokio::test]
    async fn live_view_observes_debug_log_update() {
        let (system, agent_tx) = connected_system(json!({ "dogstatsd_metrics_stats_enable": false })).await;
        let mut view = system.live(|c| &c.domains.dogstatsd.debug_log);
        assert!(!view.metrics_stats_enable);

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "dogstatsd_metrics_stats_enable",
                json!(true),
            )))
            .await
            .unwrap();

        let updated = tokio::time::timeout(Duration::from_secs(2), view.changed())
            .await
            .expect("view observes the debug-log update");
        assert!(updated.metrics_stats_enable);
        // `Deref` reflects the value returned by the last `changed`.
        assert!(view.metrics_stats_enable);
    }

    #[tokio::test]
    async fn field_view_wakes_on_its_field() {
        // Projecting straight to a single field needs no schema change and no central registration:
        // the granularity is chosen at the call site.
        let (system, agent_tx) = connected_system(json!({ "dogstatsd_metrics_stats_enable": false })).await;
        let mut stats = system.live(|c| &c.domains.dogstatsd.debug_log.metrics_stats_enable);
        assert!(!*stats);

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "dogstatsd_metrics_stats_enable",
                json!(true),
            )))
            .await
            .unwrap();

        let updated = tokio::time::timeout(Duration::from_secs(2), stats.changed())
            .await
            .expect("field view observes its field's update");
        assert!(updated);
        assert!(*stats);
    }

    #[tokio::test]
    async fn live_metric_filter_tracks_filterlist_and_match_prefix_independently() {
        let (system, agent_tx) = connected_system(json!({})).await;
        let mut metric_filter = system.live(|c| &c.domains.dogstatsd.metric_filter);
        assert!(metric_filter.values.is_empty());
        assert!(!metric_filter.match_prefix);

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "metric_filterlist",
                json!(["current.duration.max"]),
            )))
            .await
            .unwrap();

        let listed = tokio::time::timeout(Duration::from_secs(2), metric_filter.changed())
            .await
            .expect("view observes metric_filterlist updates");
        assert_eq!(listed.values, vec!["current.duration.max".to_string()]);
        assert!(!listed.match_prefix);

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "metric_filterlist_match_prefix",
                json!(true),
            )))
            .await
            .unwrap();

        let prefixed = tokio::time::timeout(Duration::from_secs(2), metric_filter.changed())
            .await
            .expect("view observes metric_filterlist_match_prefix updates");
        assert_eq!(prefixed.values, vec!["current.duration.max".to_string()]);
        assert!(prefixed.match_prefix);

        // Clearing the list leaves the match mode as configured.
        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "metric_filterlist",
                json!([]),
            )))
            .await
            .unwrap();

        let cleared = tokio::time::timeout(Duration::from_secs(2), metric_filter.changed())
            .await
            .expect("view observes metric_filterlist being cleared");
        assert!(cleared.values.is_empty());
        assert!(cleared.match_prefix);
    }

    /// Applies `updates` in order as the update loop does, over a local base with `local` and an API
    /// key. Returns the merged sources and the metric filter of the last update.
    fn streamed_metric_filter(local: Value, updates: &[ConfigUpdate]) -> (SourceTree, MetricFilter) {
        let mut local = local;
        local["api_key"] = json!(TEST_API_KEY);
        let base = SourceTree::all_explicit(local);
        let mut agent = SourceTree::empty();
        let mut last = None;
        for update in updates {
            let evaluation = evaluate(&base, &agent, update, AgentContext::Update, DECLARED_POLICY);
            let config = evaluation.stages.into_authoritative().expect("the update is accepted");
            agent = evaluation.tentative;
            last = Some((evaluation.merged, config.domains.dogstatsd.metric_filter.clone()));
        }
        last.expect("at least one update")
    }

    fn metric_filter(values: &[&str], match_prefix: bool) -> MetricFilter {
        MetricFilter {
            values: values.iter().map(|value| value.to_string()).collect(),
            match_prefix,
            prefix_rules: Vec::new(),
        }
    }

    /// The four filter-list settings as an Agent that predates the rename (before 7.87) streams them
    /// in a snapshot.
    fn filterlist_snapshot(current: (Value, bool), former: (Value, bool)) -> ConfigUpdate {
        let setting = |key: &str, value: Value| {
            // The Agent marks a value nobody configured as a default.
            let provenance = match &value {
                Value::Array(names) if names.is_empty() => StreamProvenance::Default,
                Value::Bool(false) => StreamProvenance::Default,
                _ => StreamProvenance::Explicit,
            };
            ConfigSetting::new(key, value, provenance)
        };
        ConfigUpdate::snapshot([
            setting("metric_filterlist", current.0),
            setting("metric_filterlist_match_prefix", json!(current.1)),
            setting("statsd_metric_blocklist", former.0),
            setting("statsd_metric_blocklist_match_prefix", json!(former.1)),
        ])
    }

    #[test]
    fn a_streamed_former_filterlist_applies_when_the_current_one_is_empty() {
        let (merged, filter) = streamed_metric_filter(
            json!({}),
            &[filterlist_snapshot((json!([]), false), (json!(["former"]), true))],
        );

        assert_eq!(filter, metric_filter(&["former"], true));
        assert_eq!(merged.provenance(&leaves::METRIC_FILTERLIST), Provenance::Explicit);
        assert_eq!(
            merged.provenance(&leaves::METRIC_FILTERLIST_MATCH_PREFIX),
            Provenance::Explicit
        );
        // The merged sources, which compatibility checks and the raw view read, hold current names only.
        let keys: Vec<String> = merged.flattened_keys().into_iter().map(|(key, ..)| key).collect();
        assert!(
            !keys.iter().any(|key| key.starts_with("statsd_metric_blocklist")),
            "{keys:?}"
        );
    }

    #[test]
    fn a_streamed_non_empty_filterlist_wins_with_its_own_match_prefix() {
        let (_, filter) = streamed_metric_filter(
            json!({}),
            &[filterlist_snapshot(
                (json!(["current"]), false),
                (json!(["former"]), true),
            )],
        );
        assert_eq!(filter, metric_filter(&["current"], false));

        // The match prefix pairs with the list in use, even when only the other one is set.
        let (_, filter) = streamed_metric_filter(
            json!({}),
            &[filterlist_snapshot((json!(["current"]), false), (json!([]), true))],
        );
        assert_eq!(filter, metric_filter(&["current"], false));
        let (_, filter) = streamed_metric_filter(
            json!({}),
            &[filterlist_snapshot((json!([]), true), (json!(["former"]), false))],
        );
        assert_eq!(filter, metric_filter(&["former"], false));
    }

    #[test]
    fn an_update_to_the_streamed_former_filterlist_applies() {
        let (_, filter) = streamed_metric_filter(
            json!({}),
            &[
                filterlist_snapshot((json!([]), false), (json!(["former"]), false)),
                ConfigUpdate::Partial(ConfigSetting::explicit("statsd_metric_blocklist", json!(["updated"]))),
            ],
        );
        assert_eq!(filter, metric_filter(&["updated"], false));

        // An update to a former name alone, with no current names streamed, applies too.
        let (_, filter) = streamed_metric_filter(
            json!({}),
            &[
                ConfigUpdate::snapshot([]),
                ConfigUpdate::Partial(ConfigSetting::explicit(
                    "statsd_metric_blocklist_match_prefix",
                    json!(true),
                )),
                ConfigUpdate::Partial(ConfigSetting::explicit("statsd_metric_blocklist", json!(["updated"]))),
            ],
        );
        assert_eq!(filter, metric_filter(&["updated"], true));
    }

    #[test]
    fn clearing_the_streamed_filterlist_applies_the_former_pair() {
        let snapshot = filterlist_snapshot((json!(["current"]), false), (json!(["former"]), true));
        let clear = ConfigUpdate::Partial(ConfigSetting::explicit("metric_filterlist", json!([])));
        let (_, filter) = streamed_metric_filter(json!({}), &[snapshot.clone(), clear.clone()]);
        assert_eq!(filter, metric_filter(&["former"], true));

        // Setting the current list again restores the current pair.
        let restore = ConfigUpdate::Partial(ConfigSetting::explicit("metric_filterlist", json!(["again"])));
        let (_, filter) = streamed_metric_filter(json!({}), &[snapshot, clear, restore]);
        assert_eq!(filter, metric_filter(&["again"], false));
    }

    #[test]
    fn a_defaulted_streamed_former_filterlist_does_not_shadow_the_local_one() {
        let (merged, filter) = streamed_metric_filter(
            json!({ "metric_filterlist": ["local"], "metric_filterlist_match_prefix": true }),
            &[filterlist_snapshot((json!([]), false), (json!([]), false))],
        );

        assert_eq!(filter, metric_filter(&["local"], true));
        assert_eq!(merged.provenance(&leaves::METRIC_FILTERLIST), Provenance::Explicit);
    }

    #[test]
    fn an_explicitly_cleared_streamed_filterlist_shadows_the_local_one() {
        let local = json!({ "metric_filterlist": ["request"] });
        let (merged, filter) = streamed_metric_filter(
            local.clone(),
            &[ConfigUpdate::snapshot([
                ConfigSetting::explicit("metric_filterlist", json!([])),
                ConfigSetting::new(
                    "metric_filterlist_match_prefix",
                    json!(false),
                    StreamProvenance::Default,
                ),
                ConfigSetting::new("statsd_metric_blocklist", json!([]), StreamProvenance::Default),
                ConfigSetting::new(
                    "statsd_metric_blocklist_match_prefix",
                    json!(false),
                    StreamProvenance::Default,
                ),
            ])],
        );
        assert_eq!(filter, metric_filter(&[], false));
        assert_eq!(merged.provenance(&leaves::METRIC_FILTERLIST), Provenance::Explicit);

        // Without a former list in the layer, the explicit empty current list still clears.
        let (_, filter) = streamed_metric_filter(
            local,
            &[ConfigUpdate::snapshot([
                ConfigSetting::explicit("metric_filterlist", json!([])),
                ConfigSetting::explicit("statsd_metric_blocklist_match_prefix", json!(true)),
            ])],
        );
        assert_eq!(filter, metric_filter(&[], true));
    }

    #[test]
    fn an_older_agents_match_prefix_does_not_join_the_local_filterlist() {
        let (merged, filter) = streamed_metric_filter(
            json!({ "metric_filterlist": ["local"] }),
            &[filterlist_snapshot((json!([]), false), (json!([]), true))],
        );

        assert_eq!(filter, metric_filter(&["local"], false));
        assert_eq!(merged.value("metric_filterlist_match_prefix"), None);
    }

    /// Reads `yaml` as the local loader does, moving former names onto the current ones.
    fn local_file(yaml: &str) -> Value {
        let mut local = datadog_yaml::from_str(yaml).expect("YAML parses");
        datadog_yaml::move_renamed_keys(&mut local, datadog_agent_config::datadog_renamed_keys());
        local
    }

    #[test]
    fn a_local_match_prefix_does_not_join_the_list_an_older_agent_picked() {
        // The Agent reads the same file, picks `metric_filterlist` with its default exact match, and
        // streams the former match prefix as explicit.
        let (merged, filter) = streamed_metric_filter(
            local_file("metric_filterlist: [request]\nstatsd_metric_blocklist_match_prefix: true\n"),
            &[filterlist_snapshot((json!(["request"]), false), (json!([]), true))],
        );
        assert_eq!(filter, metric_filter(&["request"], false));
        assert_eq!(
            merged.provenance(&leaves::METRIC_FILTERLIST_MATCH_PREFIX),
            Provenance::Default
        );

        // The Agent picks the former list with its default exact match.
        let (_, filter) = streamed_metric_filter(
            local_file("statsd_metric_blocklist: [request]\nmetric_filterlist_match_prefix: true\n"),
            &[filterlist_snapshot((json!([]), true), (json!(["request"]), false))],
        );
        assert_eq!(filter, metric_filter(&["request"], false));

        // When the Agent layer has no match prefix for the list it picked, the local one is removed and
        // the default exact match applies.
        let (merged, filter) = streamed_metric_filter(
            json!({ "metric_filterlist_match_prefix": true }),
            &[
                ConfigUpdate::snapshot([]),
                ConfigUpdate::Partial(ConfigSetting::explicit("statsd_metric_blocklist", json!(["request"]))),
            ],
        );
        assert_eq!(filter, metric_filter(&["request"], false));
        assert_eq!(merged.value("metric_filterlist_match_prefix"), None);
    }

    #[test]
    fn a_local_filterlist_pair_applies_when_an_older_agent_picks_no_list() {
        let (merged, filter) = streamed_metric_filter(
            local_file("statsd_metric_blocklist: [local]\nstatsd_metric_blocklist_match_prefix: true\n"),
            &[filterlist_snapshot((json!([]), false), (json!([]), false))],
        );

        assert_eq!(filter, metric_filter(&["local"], true));
        assert_eq!(
            merged.provenance(&leaves::METRIC_FILTERLIST_MATCH_PREFIX),
            Provenance::Explicit
        );
    }

    #[test]
    fn an_agent_layer_without_former_names_is_unchanged() {
        let agent = SourceTree::from_settings(&[
            ConfigSetting::explicit("metric_filterlist", json!([])),
            ConfigSetting::explicit("metric_filterlist_match_prefix", json!(true)),
        ]);

        assert_eq!(resolve_streamed_former_names(&agent), None);
    }

    /// A new `renamed_from` in the schema needs a decision on how an Agent that predates the rename
    /// streams it.
    #[test]
    fn every_renamed_setting_has_a_streamed_former_name_rule() {
        let renamed: Vec<(String, String)> = datadog_agent_config::datadog_renamed_keys()
            .iter()
            .map(|renamed| (renamed.path.join("."), renamed.former.join(".")))
            .collect();
        let handled: Vec<(String, String)> = STREAMED_FORMER_NAMES
            .iter()
            .map(|(current, former)| (current.key.to_string(), former.to_string()))
            .collect();

        assert_eq!(renamed, handled);
    }

    #[tokio::test]
    async fn live_metric_filter_tracks_prefix_rules() {
        let (system, agent_tx) = connected_system(json!({})).await;
        let mut metric_filter = system.live(|c| &c.domains.dogstatsd.metric_filter);
        assert!(metric_filter.prefix_rules.is_empty());

        agent_tx
            .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                "metric_filterlist_prefix",
                json!([
                    {
                        "prefix": "service.",
                        "except_prefix": ["service.keep."],
                        "except_exact": ["service.keep.exact"],
                    }
                ]),
            )))
            .await
            .unwrap();

        let updated = tokio::time::timeout(Duration::from_secs(2), metric_filter.changed())
            .await
            .expect("view observes metric_filterlist_prefix updates");
        assert_eq!(
            updated.prefix_rules,
            vec![MetricPrefixRule {
                prefix: "service.".to_string(),
                except_prefix: vec!["service.keep.".to_string()],
                except_exact: vec!["service.keep.exact".to_string()],
            }]
        );
    }

    #[test]
    fn a_metric_filter_prefix_value_that_is_not_a_list_of_objects_is_rejected() {
        // The Agent lifts a lone map into a list and runs with no rules for a string or a string entry.
        // ADP rejects each of these instead.
        let cases = [
            json!({ "prefix": "a." }),
            json!("a."),
            json!([{ "prefix": "a." }, "b."]),
        ];
        for value in cases {
            let sources = SourceTree::all_explicit(json!({ "metric_filterlist_prefix": value.clone() }));
            assert!(
                matches!(translate_strict(&sources), Err(Error::Deserialize { .. })),
                "{value}"
            );
        }
    }

    #[test]
    fn a_null_metric_filter_prefix_entry_is_the_empty_prefix() {
        // As in the Agent, a null entry is an empty one, whose empty prefix matches every metric. A
        // string holding a JSON list, as an environment variable supplies it, reads as that list.
        let cases = [json!([{ "prefix": "a." }, null]), json!(r#"[{"prefix": "a."}, null]"#)];
        for value in cases {
            let sources = SourceTree::all_explicit(json!({ "metric_filterlist_prefix": value.clone() }));
            let config = translate_strict(&sources).unwrap_or_else(|e| panic!("{value}: {e}"));
            assert_eq!(
                config.domains.dogstatsd.metric_filter.prefix_rules,
                vec![
                    MetricPrefixRule {
                        prefix: "a.".to_string(),
                        except_prefix: Vec::new(),
                        except_exact: Vec::new(),
                    },
                    MetricPrefixRule {
                        prefix: String::new(),
                        except_prefix: Vec::new(),
                        except_exact: Vec::new(),
                    },
                ],
                "{value}"
            );
        }
    }

    #[tokio::test]
    async fn live_stream_yields_each_change() {
        let (system, agent_tx) = connected_system(json!({})).await;
        let mut levels = Box::pin(system.live(|c| &c.control.logging.level).into_stream());

        for level in ["debug", "warn"] {
            agent_tx
                .send(ConfigUpdate::Partial(ConfigSetting::explicit(
                    "log_level",
                    json!(level),
                )))
                .await
                .unwrap();

            let updated = tokio::time::timeout(Duration::from_secs(2), levels.next())
                .await
                .expect("the stream observes the log level update");
            assert_eq!(updated.as_deref(), Some(level));
        }
    }

    #[tokio::test]
    async fn live_views_reflect_startup_configuration() {
        let system = standalone_system(json!({ "dogstatsd_metrics_stats_enable": true })).expect("system builds");
        let config = system.config();

        let debug_log = system.live(|c| &c.domains.dogstatsd.debug_log);
        assert_eq!(&*debug_log, &config.domains.dogstatsd.debug_log);

        let prefix_filter = system.live(|c| &c.domains.dogstatsd.prefix_filter);
        assert_eq!(&*prefix_filter, &config.domains.dogstatsd.prefix_filter);

        let multi_region_failover = system.live(|c| &c.domains.multi_region_failover);
        assert_eq!(&*multi_region_failover, &config.domains.multi_region_failover);

        // Nothing publishes an update, so each view is fixed, also through the handle.
        assert!(debug_log.is_fixed() && prefix_filter.is_fixed() && multi_region_failover.is_fixed());
        assert!(system
            .current_handle()
            .live(|c| &c.domains.multi_region_failover)
            .is_fixed());
    }

    #[test]
    fn translate_small_map_through_witness_and_seed() {
        // A small raw source map exercising a scalar conversion, an enum parse, a duration parse, the
        // raw endpoint inputs, and one seeded Saluki-only field.
        let sources = SourceTree::all_explicit(json!({
            "api_key": "abc",
            "dd_url": "https://custom.example.com",
            "dogstatsd_port": 9125,
            "dogstatsd_tag_cardinality": "high",
            "expected_tags_duration": "15s",
            "provider_kind": "gke-autopilot",
            "eks_fargate": true,
            "kubernetes_kubelet_nodename": "fargate-node",
            "cluster_name": "fargate-cluster",
            "telemetry": { "dogstatsd_origin": true },
            "dogstatsd_tcp_port": 8126,
        }));
        let value = sources.to_value();
        let datadog: DatadogConfiguration = serde_json::from_value(value.clone()).expect("datadog source deserializes");
        let saluki: SalukiOnly = serde_json::from_value(value).expect("saluki-only source deserializes");

        let (config, errors) = translate(&datadog, &saluki, &sources);
        assert!(errors.is_none(), "translation of a valid map records no error");

        // Driven scalar conversion: i64 -> u16.
        assert_eq!(config.domains.dogstatsd.listeners.port, 9125);
        // Driven enum parse.
        assert_eq!(
            config.domains.dogstatsd.origin.tag_cardinality,
            OriginTagCardinality::High
        );
        // Driven `format: duration` parse: a Go duration string becomes a `Duration`.
        assert_eq!(config.shared.tags.expected_tags_duration, Duration::from_secs(15));
        // Shared deployment inputs used to derive static tags for both DogStatsD and OTLP.
        assert_eq!(config.shared.static_tags.provider_kind, "gke-autopilot");
        assert!(config.shared.static_tags.eks_fargate);
        assert_eq!(config.shared.static_tags.kubernetes_kubelet_nodename, "fargate-node");
        assert_eq!(config.shared.static_tags.cluster_name, "fargate-cluster");
        // Driven bool in a nested Datadog section.
        assert!(config.domains.dogstatsd.telemetry.origin_breakdown);
        // Raw endpoint inputs: carried through without selecting a primary endpoint here.
        assert_eq!(config.shared.endpoints.api_key, "abc");
        assert!(config.shared.endpoints.dd_url.is_explicit());
        assert_eq!(config.shared.endpoints.dd_url.value, "https://custom.example.com");
        // Seeded Saluki-only field.
        assert_eq!(config.domains.dogstatsd.listeners.tcp_port, 8126);
    }

    /// Datadog-defined aggregation keys reach their typed model fields through the witness translator.
    #[test]
    fn datadog_aggregation_keys_reach_the_model() {
        let sources = SourceTree::all_explicit(json!({
            "dogstatsd_expiry_seconds": 60,
            "dogstatsd_flush_incomplete_buckets": true,
        }));
        let value = sources.to_value();
        let datadog: DatadogConfiguration = serde_json::from_value(value.clone()).expect("datadog source deserializes");
        let saluki: SalukiOnly = serde_json::from_value(value).expect("saluki-only source deserializes");

        let (config, errors) = translate(&datadog, &saluki, &sources);
        assert!(errors.is_none(), "translation of a valid map records no error");

        let aggregation = &config.domains.dogstatsd.aggregation;
        assert_eq!(aggregation.counter_expiry_seconds, Some(60));
        assert!(aggregation.flush_open_windows);
    }

    /// Every setting recovers. A bad update keeps the previous Agent value.
    const KEEP_PREVIOUS: PolicyLookup = |_| RecoveryPolicy {
        local: LocalRecovery::Defer,
        initial: InitialRecovery::UseLocalOrDefault,
        update: UpdateRecovery::KeepPrevious,
    };

    /// Every setting recovers. A bad update falls back to the local value or the schema default.
    const USE_LOCAL: PolicyLookup = |leaf| RecoveryPolicy {
        update: UpdateRecovery::UseLocalOrDefault,
        ..KEEP_PREVIOUS(leaf)
    };

    /// Only `dogstatsd_workers_count` recovers.
    const KEEP_PREVIOUS_WORKERS: PolicyLookup = |leaf| {
        if leaf.key == WORKERS {
            KEEP_PREVIOUS(leaf)
        } else {
            RecoveryPolicy::REJECT
        }
    };

    const WORKERS: &str = "dogstatsd_workers_count";
    const WORKERS_REASON: &str = "worker count must be greater than or equal to 0";

    /// A connected system that applies one update at a time.
    struct Connected {
        system: ConfigurationSystem,
        updates: ConfigurationUpdates,
        agent_tx: mpsc::Sender<ConfigUpdate>,
    }

    /// What a [`Connected`] retains: the model, the merged sources, and the Agent layer.
    type Retained = (Arc<SalukiConfiguration>, Arc<SourceTree>, SourceTree);

    impl Connected {
        /// Starts with `local` and the first snapshot `first`, and also returns the logged events.
        ///
        /// Adds an API key to `local` if it has none.
        fn start(
            mut local: Value, first: Vec<ConfigSetting>, policy_of: PolicyLookup,
        ) -> (Result<Self, Error>, Vec<CapturedEvent>) {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .expect("the runtime builds");
            local
                .as_object_mut()
                .expect("the local sources are an object")
                .entry("api_key")
                .or_insert(json!(TEST_API_KEY));
            let (agent_tx, agent_rx) = mpsc::channel(1);
            agent_tx
                .try_send(ConfigUpdate::snapshot(first))
                .expect("the stream has room");
            let (result, events) = log_capture::capture(|| {
                runtime.block_on(ConfigurationSystem::connected(
                    agent_rx,
                    SourceTree::all_explicit(local),
                    policy_of,
                ))
            });
            let connected = result.map(|(system, updates)| {
                let connected = Self {
                    system,
                    updates,
                    agent_tx,
                };
                connected.assert_reproducible();
                connected
            });
            (connected, events)
        }

        /// Applies `update` and returns the logged events.
        fn apply(&self, update: ConfigUpdate) -> Vec<CapturedEvent> {
            self.agent_tx.try_send(update).expect("the stream has room");
            // The task handles the queued update on its first poll, and then waits for the next one.
            let (ended, events) = log_capture::capture(|| self.updates.run().now_or_never());
            assert!(ended.is_none(), "the update task should wait for the next update");
            self.assert_reproducible();
            events
        }

        /// Applies `update`, checks that nothing changes, and returns the text of the one rejection.
        #[track_caller]
        fn assert_rejects(&self, update: ConfigUpdate) -> String {
            let before = self.retained();
            let events = self.apply(update);
            assert!(self.retained() == before, "a rejected update should change nothing");
            assert!(
                recoveries(&events).is_empty(),
                "a rejected update should report no recovery"
            );
            let mut rejections: Vec<_> = events
                .into_iter()
                .filter(|event| event.fields["message"].starts_with("Rejected configuration update"))
                .collect();
            assert_eq!(rejections.len(), 1);
            rejections
                .remove(0)
                .fields
                .remove("error")
                .expect("the rejection has an error")
        }

        fn retained(&self) -> Retained {
            let state = self.updates.state.try_lock().expect("no update runs");
            (self.system.config(), self.system.sources(), state.agent.clone())
        }

        /// Checks that the retained layers still produce the retained sources and model.
        #[track_caller]
        fn assert_reproducible(&self) {
            let (config, sources, agent) = self.retained();
            let state = self.updates.state.try_lock().expect("no update runs");
            assert!(overlay_agent_layer(&state.base, &agent) == *sources);
            assert!(translate_authoritative(&sources).expect("the accepted sources translate") == *config);
        }

        fn workers(&self) -> usize {
            self.system.config().domains.dogstatsd.listeners.workers_count
        }

        fn log_level(&self) -> String {
            self.system.config().control.logging.level.clone()
        }
    }

    /// Starts a [`Connected`] whose first snapshot needs no recovery.
    fn connect(local: Value, first: Vec<ConfigSetting>, policy_of: PolicyLookup) -> Connected {
        let (connected, events) = Connected::start(local, first, policy_of);
        assert!(recoveries(&events).is_empty());
        connected.unwrap_or_else(|error| panic!("the first snapshot should be accepted: {error}"))
    }

    /// Returns the fields of each recovery warning in `events`.
    fn recoveries(events: &[CapturedEvent]) -> Vec<HashMap<&str, &str>> {
        events
            .iter()
            .filter(|event| event.fields["message"].ends_with("accepted with recovery."))
            .map(|event| {
                assert_eq!(event.level, tracing::Level::WARN);
                event
                    .fields
                    .iter()
                    .map(|(name, value)| (name.as_str(), value.as_str()))
                    .collect()
            })
            .collect()
    }

    /// Checks that `events` has one recovery warning, for the worker count, with these `outcome` fields.
    #[track_caller]
    fn assert_workers_recovery(events: &[CapturedEvent], message: &str, outcome: &[(&str, &str)]) {
        let mut expected = HashMap::from([
            ("message", message),
            ("key", WORKERS),
            ("reason", WORKERS_REASON),
            ("errors", "1"),
            ("provenance", "explicit"),
        ]);
        expected.extend(outcome.iter().copied());
        assert_eq!(recoveries(events), [expected]);
    }

    fn explicit(key: &str, value: Value) -> ConfigSetting {
        ConfigSetting::explicit(key, value)
    }

    fn partial(key: &str, value: Value) -> ConfigUpdate {
        ConfigUpdate::Partial(explicit(key, value))
    }

    #[test]
    fn a_bad_first_snapshot_uses_the_local_value_or_the_schema_default() {
        for (local, workers, source) in [(json!({ WORKERS: 3 }), 3, "local"), (json!({}), 0, "schema_default")] {
            let first = vec![explicit(WORKERS, json!(-1)), explicit("log_level", json!("error"))];
            let (connected, events) = Connected::start(local, first, KEEP_PREVIOUS);

            let connected = connected.unwrap_or_else(|error| panic!("{source}: {error}"));
            assert_eq!(connected.workers(), workers, "{source}");
            assert_eq!(connected.log_level(), "error", "{source}");
            assert_workers_recovery(
                &events,
                "Initial configuration accepted with recovery.",
                &[
                    ("event", "snapshot"),
                    ("context", "initial"),
                    ("action", "use_local_or_default"),
                    ("effective_source", source),
                ],
            );
        }
    }

    #[test]
    fn a_bad_worker_count_gives_the_same_result_in_one_snapshot_or_in_separate_updates() {
        #[track_caller]
        fn assert_accepted(connected: &Connected, workers: usize, log_level: &str) {
            assert_eq!(
                (connected.workers(), connected.log_level().as_str()),
                (workers, log_level)
            );
            assert_eq!(connected.system.raw_snapshot()()[WORKERS], json!(workers));
            assert_eq!(
                connected.system.sources().provenance(&leaves::DOGSTATSD_WORKERS_COUNT),
                Provenance::Explicit
            );
        }
        let start = || {
            connect(
                json!({}),
                vec![explicit(WORKERS, json!(4)), explicit("log_level", json!("warn"))],
                DECLARED_POLICY,
            )
        };
        let assert_kept_previous = |events: &[CapturedEvent], event| {
            assert_workers_recovery(
                events,
                "Configuration update accepted with recovery.",
                &[
                    ("event", event),
                    ("context", "update"),
                    ("action", "keep_previous"),
                    ("effective_source", "previous"),
                    ("retained_provenance", "explicit"),
                ],
            );
        };

        let connected = start();
        let events = connected.apply(ConfigUpdate::snapshot([
            explicit(WORKERS, json!(-1)),
            explicit("log_level", json!("error")),
        ]));
        assert_accepted(&connected, 4, "error");
        assert_kept_previous(&events, "snapshot");

        let separate = start();
        let events = separate.apply(partial(WORKERS, json!(-1)));
        assert_kept_previous(&events, "partial");
        let events = separate.apply(partial("log_level", json!("error")));
        assert!(recoveries(&events).is_empty());
        assert!(separate.retained() == connected.retained());

        // The bad value is gone from the sources, so an unrelated update succeeds without another recovery.
        let events = connected.apply(partial("dogstatsd_port", json!(9125)));
        assert!(recoveries(&events).is_empty());
        assert_accepted(&connected, 4, "error");
        assert_eq!(connected.system.config().domains.dogstatsd.listeners.port, 9125);

        let events = connected.apply(partial(WORKERS, json!(6)));
        assert!(recoveries(&events).is_empty());
        assert_accepted(&connected, 6, "error");
        assert_eq!(connected.system.config().domains.dogstatsd.listeners.port, 9125);
        assert_eq!(connected.system.raw_snapshot()()["dogstatsd_port"], json!(9125));

        // A bad port has no recovery, so ADP keeps nothing from this snapshot.
        let error = connected.assert_rejects(ConfigUpdate::snapshot([
            explicit(WORKERS, json!(-1)),
            explicit("dogstatsd_port", json!(-1)),
            explicit("log_level", json!("debug")),
        ]));
        assert!(error.contains(WORKERS) && error.contains("dogstatsd_port"), "{error}");
        assert_accepted(&connected, 6, "error");
    }

    #[test]
    fn keep_previous_without_a_previous_agent_value_uses_the_local_value_or_the_schema_default() {
        for (local, workers, source) in [(json!({ WORKERS: 3 }), 3, "local"), (json!({}), 0, "schema_default")] {
            let connected = connect(local, vec![], KEEP_PREVIOUS);

            let events = connected.apply(partial(WORKERS, json!(-1)));

            assert_eq!(connected.workers(), workers, "{source}");
            assert_workers_recovery(
                &events,
                "Configuration update accepted with recovery.",
                &[
                    ("event", "partial"),
                    ("context", "update"),
                    ("action", "keep_previous"),
                    ("effective_source", source),
                ],
            );
        }
    }

    #[test]
    fn keep_previous_restores_an_agent_default_as_a_default() {
        for (local, workers, outcome) in [
            (json!({ WORKERS: 3 }), 3, vec![("effective_source", "local")]),
            (
                json!({}),
                8,
                vec![("effective_source", "previous"), ("retained_provenance", "default")],
            ),
        ] {
            let default = ConfigSetting::new(WORKERS, json!(8), StreamProvenance::Default);
            let connected = connect(local, vec![default], KEEP_PREVIOUS);

            let events = connected.apply(partial(WORKERS, json!(-1)));

            assert_eq!(connected.workers(), workers);
            let (_, _, agent) = connected.retained();
            assert_eq!(agent.value(WORKERS), Some(&json!(8)));
            assert_eq!(agent.provenance(&leaves::DOGSTATSD_WORKERS_COUNT), Provenance::Default);
            let mut expected = vec![("event", "partial"), ("context", "update"), ("action", "keep_previous")];
            expected.extend(outcome);
            assert_workers_recovery(&events, "Configuration update accepted with recovery.", &expected);
        }
    }

    #[test]
    fn an_update_can_use_the_local_value_or_the_schema_default() {
        for (local, workers, source) in [(json!({ WORKERS: 3 }), 3, "local"), (json!({}), 0, "schema_default")] {
            // The previous Agent value must not come back.
            let connected = connect(local, vec![explicit(WORKERS, json!(4))], USE_LOCAL);

            let events = connected.apply(partial(WORKERS, json!(-1)));

            assert_eq!(connected.workers(), workers, "{source}");
            assert_workers_recovery(
                &events,
                "Configuration update accepted with recovery.",
                &[
                    ("event", "partial"),
                    ("context", "update"),
                    ("action", "use_local_or_default"),
                    ("effective_source", source),
                ],
            );
        }
    }

    #[test]
    fn a_reconnect_snapshot_uses_the_update_action_and_applies_its_removals() {
        // The initial action would use the local worker count.
        let connected = connect(
            json!({ WORKERS: 3, "log_level": "warn" }),
            vec![explicit(WORKERS, json!(4)), explicit("log_level", json!("error"))],
            KEEP_PREVIOUS,
        );

        let events = connected.apply(ConfigUpdate::snapshot([explicit(WORKERS, json!(-1))]));

        assert_eq!((connected.workers(), connected.log_level().as_str()), (4, "warn"));
        let warnings = recoveries(&events);
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            (warnings[0]["context"], warnings[0]["action"]),
            ("update", "keep_previous")
        );
    }

    #[test]
    fn a_previous_value_that_does_not_fit_the_new_settings_rejects_the_update() {
        let connected = connect(
            json!({}),
            vec![explicit("forwarder_backoff_max", json!(100))],
            KEEP_PREVIOUS,
        );

        let error = connected.assert_rejects(ConfigUpdate::snapshot([
            explicit("forwarder_backoff_base", json!(200)),
            explicit("forwarder_backoff_max", json!(1e100)),
        ]));

        assert_eq!(
            error,
            "2 config translation error(s):\n  - error translating config key `forwarder_backoff_max`, must be a number \
             of seconds that fits in a duration\n  - error translating config key `forwarder_backoff_max`, must be \
             greater than or equal to `forwarder_backoff_base`"
        );
    }

    #[test]
    fn a_failed_default_that_no_layer_holds_rejects_the_update() {
        let connected = connect(json!({}), vec![], KEEP_PREVIOUS);

        // The schema default of `forwarder_backoff_max` is too small, so there is no value to replace.
        let error = connected.assert_rejects(partial("forwarder_backoff_base", json!(1000)));

        assert!(error.contains("`forwarder_backoff_max`"), "{error}");
    }

    #[test]
    fn one_setting_that_rejects_rejects_everything_with_every_error() {
        let bad = || {
            vec![
                explicit(WORKERS, json!(-1)),
                explicit("dogstatsd_port", json!(-1)),
                explicit("log_level", json!("error")),
            ]
        };
        let connected = connect(json!({}), vec![explicit(WORKERS, json!(4))], KEEP_PREVIOUS_WORKERS);
        let (startup, events) = Connected::start(json!({}), bad(), KEEP_PREVIOUS_WORKERS);
        assert!(recoveries(&events).is_empty());
        let Err(startup) = startup else {
            panic!("the first snapshot should be rejected");
        };

        for error in [
            connected.assert_rejects(ConfigUpdate::snapshot(bad())),
            startup.to_string(),
        ] {
            assert!(error.starts_with("2 config translation error(s):"), "{error}");
            assert!(error.contains(WORKERS) && error.contains("dogstatsd_port"), "{error}");
        }
    }

    #[test]
    fn a_validation_failure_after_a_recovery_rejects_without_a_recovery_warning() {
        // The translator warns that it replaces the unknown mode, which would be wrong to log for a rejected snapshot.
        let bad = || {
            vec![
                explicit(WORKERS, json!(-1)),
                explicit("api_key", json!("")),
                explicit("ecs_deployment_mode", json!("bogus")),
            ]
        };
        let connected = connect(json!({}), vec![explicit(WORKERS, json!(4))], KEEP_PREVIOUS);

        let error = connected.assert_rejects(ConfigUpdate::snapshot(bad()));
        assert_eq!(error, Error::MissingApiKey.to_string());

        let (startup, events) = Connected::start(json!({}), bad(), KEEP_PREVIOUS);
        assert!(matches!(startup, Err(Error::MissingApiKey)));
        assert!(!events
            .iter()
            .any(|event| event.fields.values().any(|value| value.contains("ecs_deployment_mode"))));
        assert!(recoveries(&events).is_empty());
    }

    #[test]
    fn two_bad_entries_in_one_list_recover_the_whole_list_once() {
        let entry = |name: &str| json!({ "metric_name": name, "action": "exclude", "tags": ["host"] });
        let connected = connect(
            json!({}),
            vec![explicit("metric_tag_filterlist", json!([entry("previous")]))],
            KEEP_PREVIOUS,
        );

        let events = connected.apply(partial(
            "metric_tag_filterlist",
            json!([entry("new"), "bad", entry("newer"), "worse"]),
        ));

        let config = connected.system.config();
        let names: Vec<_> = config
            .domains
            .dogstatsd
            .tag_filterlist
            .iter()
            .map(|entry| entry.metric_name.as_str())
            .collect();
        assert_eq!(names, ["previous"]);
        let warnings = recoveries(&events);
        assert_eq!(warnings.len(), 1);
        assert_eq!((warnings[0]["errors"], warnings[0]["entry"]), ("2", "1"));
    }

    #[test]
    fn a_snapshot_that_reveals_a_deferred_local_value_is_rejected_and_later_updates_apply() {
        let connected = connect(
            json!({ WORKERS: -1, "log_level": "info" }),
            vec![explicit(WORKERS, json!(4))],
            KEEP_PREVIOUS,
        );

        // The Agent didn't supply the bad value, so its policy doesn't apply.
        for snapshot in [
            vec![explicit("log_level", json!("error"))],
            vec![
                explicit("log_level", json!("error")),
                ConfigSetting::new(WORKERS, json!(0), StreamProvenance::Default),
            ],
        ] {
            let error = connected.assert_rejects(ConfigUpdate::snapshot(snapshot));
            assert!(error.contains(WORKERS), "{error}");
            assert_eq!((connected.workers(), connected.log_level().as_str()), (4, "info"));
        }

        connected.apply(partial("log_level", json!("warn")));
        assert_eq!((connected.workers(), connected.log_level().as_str()), (4, "warn"));
    }

    #[test]
    fn a_translation_warning_is_logged_once_however_many_passes_run() {
        const WARNS: &str = "ecs_deployment_mode";
        const REJECT: PolicyLookup = |_| RecoveryPolicy::REJECT;
        for (policy_of, workers) in [
            // One pass that translates, one that rejects, and a recovery with two passes.
            (KEEP_PREVIOUS, 5),
            (REJECT, -1),
            (KEEP_PREVIOUS, -1),
        ] {
            let connected = connect(json!({}), vec![], policy_of);

            let events = connected.apply(ConfigUpdate::snapshot([
                explicit(WARNS, json!("bogus")),
                explicit(WORKERS, json!(workers)),
            ]));

            let count = events
                .iter()
                .filter(|event| event.fields["message"].contains(WARNS))
                .count();
            assert_eq!(count, 1, "{workers}");
        }
    }

    #[test]
    fn no_recovery_warning_contains_the_bad_value() {
        for settings in bad_snapshots() {
            let update = ConfigUpdate::snapshot(settings.clone());
            let evaluation = evaluate(
                &SourceTree::empty(),
                &SourceTree::empty(),
                &update,
                AgentContext::Initial,
                DECLARED_POLICY,
            );
            let Stages::Untranslatable { errors } = evaluation.stages else {
                panic!("the snapshot should fail translation");
            };
            let failed: BTreeSet<_> = errors.into_iter().map(|error| error.key()).collect();

            let connected = connect(json!({}), vec![], KEEP_PREVIOUS);
            let updated = connected.apply(update);
            let (started, initial) = Connected::start(json!({}), settings, KEEP_PREVIOUS);
            started.unwrap_or_else(|error| panic!("every bad value should be replaced: {error}"));

            for events in [updated, initial] {
                let warnings = recoveries(&events);
                assert_eq!(warnings.len(), failed.len());
                assert_eq!(
                    warnings.iter().map(|warning| warning["key"]).collect::<BTreeSet<_>>(),
                    failed
                );
                for value in warnings.iter().flat_map(|warning| warning.values()) {
                    assert_omits_marker(value);
                }
            }
        }
    }
}
