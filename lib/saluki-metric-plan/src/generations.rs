//! Zero-loss live generation switching and exact bucket-boundary cuts for [`FusedMetricEngine`].
//!
//! Incoming batches are stamped at the single admission point with an [`AdmissionStamp`] (`timestamp_secs`, `epoch`,
//! `generation`)—side-carried rather than bloating shared `EventsBuffer` headers.
//!
//! When a new plan is installed:
//! - **Stateless-only changes** (for example, metric or tag filterlist updates) switch atomically in place and
//!   transfer every unchanged stateful [`AggregateCore`][saluki_transform_kernels::aggregate::AggregateCore] directly to
//!   the new generation.
//! - **Stateful changes** (for example, changing an aggregation window from 10 seconds to 15 seconds) schedule an exact
//!   cut at the next shared bucket boundary (`t_cut`, a multiple of the LCM of affected old and new window durations).
//!   Metrics stamped `< t_cut` route to the old generation; metrics stamped `>= t_cut` route to the new generation; at
//!   `t_cut`, the old generation drains all closed buckets and retires with zero dropped or duplicated metrics.
//!
//! # Formal Safety Invariants and Proof Matrix
//!
//! Every transition in [`GenerationManager`] upholds six invariants, verified by deterministic unit tests and
//! step-by-step deterministic simulation testing (DST) against an independent shadow oracle:
//!
//! | ID | Invariant | Verified By |
//! |----|-----------|-------------|
//! | **P1** | **Bucket Partitioning:** Admitted samples at `t_a < t_cut` execute on `g_old`, `t_a >= t_cut` on `g_new`; emitted bucket intervals `[ts, ts + W)` never overlap or straddle `t_cut`. | `stateful_window_change_executes_exact_lcm_cut_with_zero_loss_or_duplication`, `property_test_dst_multi_type_conservation_and_bucket_non_overlap` |
//! | **P2** | **Multi-Type Conservation:** Across arbitrary ingests, flushes, stateless reloads, stateful cuts, superseding cuts, and rollbacks, 100% of admitted counter sums, distribution sample counts/sums, and set cardinalities are conserved with zero loss and zero duplication. | `property_test_dst_multi_type_conservation_and_bucket_non_overlap` |
//! | **P3** | **Stateless State Preservation & Filter Causality:** Stateless reloads preserve all in-flight stateful cores; pre-reload buffered samples of a newly blocked metric still flush, while post-reload samples are dropped. | `stateless_reload_switches_atomically_and_preserves_inflight_aggregate_state`, `property_test_dst_multi_type_conservation_and_bucket_non_overlap` |
//! | **P4** | **Clock-Skew Monotonicity:** Backward wall-clock jumps (`now_secs < max_observed_ts`) never schedule `t_cut <= max_observed_ts` (covering both admitted samples and already-flushed buckets). | `backward_clock_skew_before_install_never_cuts_behind_admitted_buckets`, `property_test_dst_multi_type_conservation_and_bucket_non_overlap` |
//! | **P5** | **Chained Stateful Alignment:** In multi-aggregate DAGs (`agg1 -> agg2`), `t_cut` aligns to the LCM of all old and new stateful windows, and rewiring stateful graph position forces a cut. | `chained_two_aggregate_cut_preserves_every_sample_when_upstream_window_changes`, `diff_plans_detects_rewired_stateful_graph_position`, `property_test_dst_chained_two_aggregate_cuts_conserve_exact_totals` |
//! | **P6** | **Lifecycle & Shutdown Safety:** Superseding or canceling a pending cut before `t_cut`, rolling back to `last_known_good`, and shutting down before `t_cut` all drain cleanly with zero loss and never activate an unreached generation. | `superseding_pending_cut_before_boundary_replaces_staged_plan_cleanly`, `canceling_pending_cut_with_stateless_reload_preserves_state`, `shutdown_before_pending_cut_drains_old_generation_without_activating_new`, `property_test_dst_shutdown_at_arbitrary_point_conserves_all_samples` |

use std::collections::{BTreeMap, BTreeSet};

use saluki_core::data_model::event::metric::Metric;
use saluki_error::{generic_error, GenericError};

use crate::{
    effects::operator_spec,
    engine::FusedMetricEngine,
    interpreter::RuntimeBindings,
    ir::{NodeId, Op},
    validate::ValidatedPlan,
};

/// Monotonically increasing identifier for an installed plan generation.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub struct GenerationId(pub u64);

impl GenerationId {
    /// Returns the next generation ID.
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

/// Side-carried admission metadata stamped at the region's single admission point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AdmissionStamp {
    /// Wall-clock admission timestamp in Unix seconds (`t_a`).
    pub timestamp_secs: u64,

    /// Monotonically increasing transition epoch.
    pub epoch: u64,

    /// Generation that accepted this batch.
    pub generation: GenerationId,
}

/// Semantic diff between an active [`ValidatedPlan`] and a candidate replacement.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PlanDiff {
    /// Stateful nodes (`Op::Aggregate`) with identical ID and parameters whose state transfers directly.
    pub unchanged_stateful: BTreeSet<NodeId>,

    /// Stateful nodes added, removed, or modified in parameters, requiring a bucket-boundary cut.
    pub changed_stateful: BTreeSet<NodeId>,

    /// Stateless nodes with identical ID and parameters.
    pub unchanged_stateless: BTreeSet<NodeId>,

    /// Stateless nodes added, removed, or modified.
    pub changed_stateless: BTreeSet<NodeId>,
}

impl PlanDiff {
    /// Returns `true` when installing the new plan requires a bucket-boundary cut rather than an immediate swap.
    pub fn requires_cut(&self) -> bool {
        !self.changed_stateful.is_empty()
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct StatefulRoutingSignature {
    upstream_sources: BTreeSet<String>,
    upstream_stateful: BTreeSet<NodeId>,
    downstream_targets: BTreeSet<String>,
    downstream_stateful: BTreeSet<NodeId>,
}

fn stateful_routing_signature(plan: &ValidatedPlan, target_id: &NodeId) -> StatefulRoutingSignature {
    let nodes: BTreeMap<&NodeId, &Op> = plan.plan().nodes.iter().map(|n| (&n.id, &n.op)).collect();
    let mut incoming: BTreeMap<&NodeId, Vec<&NodeId>> = BTreeMap::new();
    let mut outgoing: BTreeMap<&NodeId, Vec<&NodeId>> = BTreeMap::new();
    for edge in &plan.plan().edges {
        incoming.entry(&edge.to).or_default().push(&edge.from);
        outgoing.entry(&edge.from).or_default().push(&edge.to);
    }

    let mut sig = StatefulRoutingSignature::default();

    // Walk backward from `target_id` to collect reachable sources and upstream stateful nodes.
    let mut seen_up: BTreeSet<&NodeId> = BTreeSet::new();
    let mut stack_up: Vec<&NodeId> = incoming.get(target_id).cloned().unwrap_or_default();
    while let Some(node_id) = stack_up.pop() {
        if !seen_up.insert(node_id) {
            continue;
        }
        if let Some(op) = nodes.get(node_id) {
            if let Op::Source { stream } = op {
                sig.upstream_sources.insert(stream.clone());
            } else if operator_spec(op).stateful {
                sig.upstream_stateful.insert(node_id.clone());
            }
        }
        if let Some(preds) = incoming.get(node_id) {
            stack_up.extend(preds.iter().copied());
        }
    }

    // Walk forward from `target_id` to collect reachable emit targets and downstream stateful nodes.
    let mut seen_down: BTreeSet<&NodeId> = BTreeSet::new();
    let mut stack_down: Vec<&NodeId> = outgoing.get(target_id).cloned().unwrap_or_default();
    while let Some(node_id) = stack_down.pop() {
        if !seen_down.insert(node_id) {
            continue;
        }
        if let Some(op) = nodes.get(node_id) {
            if let Op::Emit { target } = op {
                sig.downstream_targets.insert(target.clone());
            } else if operator_spec(op).stateful {
                sig.downstream_stateful.insert(node_id.clone());
            }
        }
        if let Some(succs) = outgoing.get(node_id) {
            stack_down.extend(succs.iter().copied());
        }
    }

    sig
}

/// Computes the semantic diff between `old` and `new` validated plans.
pub fn diff_plans(old: &ValidatedPlan, new: &ValidatedPlan) -> PlanDiff {
    let old_nodes: BTreeMap<&NodeId, &Op> = old.plan().nodes.iter().map(|n| (&n.id, &n.op)).collect();
    let new_nodes: BTreeMap<&NodeId, &Op> = new.plan().nodes.iter().map(|n| (&n.id, &n.op)).collect();

    let all_ids: BTreeSet<&NodeId> = old_nodes.keys().chain(new_nodes.keys()).copied().collect();
    let mut diff = PlanDiff::default();

    for id in all_ids {
        match (old_nodes.get(id), new_nodes.get(id)) {
            (Some(old_op), Some(new_op)) => {
                let is_stateful = operator_spec(old_op).stateful || operator_spec(new_op).stateful;
                let same_stateful_routing =
                    !is_stateful || stateful_routing_signature(old, id) == stateful_routing_signature(new, id);
                if old_op == new_op && same_stateful_routing {
                    if is_stateful {
                        diff.unchanged_stateful.insert(id.clone());
                    } else {
                        diff.unchanged_stateless.insert(id.clone());
                    }
                } else if is_stateful {
                    diff.changed_stateful.insert(id.clone());
                } else {
                    diff.changed_stateless.insert(id.clone());
                }
            }
            (Some(op), None) | (None, Some(op)) => {
                if operator_spec(op).stateful {
                    diff.changed_stateful.insert(id.clone());
                } else {
                    diff.changed_stateless.insert(id.clone());
                }
            }
            (None, None) => {}
        }
    }

    diff
}

/// Computes the earliest shared bucket boundary strictly greater than `now_secs` that aligns with every window width
/// in `window_widths_secs`.
///
/// If `window_widths_secs` is empty, returns `now_secs + 1` (checked for overflow).
pub fn compute_shared_cut_boundary(window_widths_secs: &[u64], now_secs: u64) -> Result<u64, GenericError> {
    let mut stride: u64 = 1;
    for &width in window_widths_secs {
        if width > 0 {
            stride =
                checked_lcm(stride, width).ok_or_else(|| generic_error!("shared cut boundary LCM overflowed u64"))?;
        }
    }

    let next_index = (now_secs / stride)
        .checked_add(1)
        .ok_or_else(|| generic_error!("shared cut boundary index overflowed u64"))?;
    let next_multiple = next_index
        .checked_mul(stride)
        .ok_or_else(|| generic_error!("shared cut boundary timestamp overflowed u64"))?;
    let min_next = now_secs
        .checked_add(1)
        .ok_or_else(|| generic_error!("shared cut boundary minimum timestamp overflowed u64"))?;
    Ok(next_multiple.max(min_next))
}

const fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

const fn checked_lcm(a: u64, b: u64) -> Option<u64> {
    if a == 0 || b == 0 {
        return Some(0);
    }
    (a / gcd(a, b)).checked_mul(b)
}

/// Result of installing a new plan generation via [`GenerationManager::install`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallOutcome {
    /// Plan switched atomically immediately (stateless changes only), transferring unchanged stateful cores.
    SwitchedImmediately {
        /// Newly active generation ID.
        generation: GenerationId,
        /// Number of unchanged stateful cores transferred without reset.
        reused_stateful_nodes: usize,
    },

    /// Stateful change detected; cut scheduled at the exact shared bucket boundary `cut_timestamp_secs`.
    ScheduledCut {
        /// Generation ID that will take over at `cut_timestamp_secs`.
        generation: GenerationId,
        /// Exact Unix timestamp (seconds) where traffic cuts from old to new generation.
        cut_timestamp_secs: u64,
    },
}

struct ActiveGeneration {
    id: GenerationId,
    plan: ValidatedPlan,
    engine: FusedMetricEngine,
}

struct PendingCut {
    cut_timestamp_secs: u64,
    unchanged_stateful: BTreeSet<NodeId>,
    next: ActiveGeneration,
}

/// Manages live plan generations, admission stamping, state transfer, bucket-boundary cuts, and rollback.
pub struct GenerationManager {
    active: ActiveGeneration,
    pending_cut: Option<PendingCut>,
    last_known_good: Option<ValidatedPlan>,
    bindings: RuntimeBindings,
    epoch: u64,
    next_gen_id: GenerationId,
    max_observed_ts: u64,
}

impl GenerationManager {
    /// Creates a new `GenerationManager` starting at generation `1`.
    pub fn new(initial_plan: ValidatedPlan, bindings: RuntimeBindings) -> Result<Self, GenericError> {
        let engine = FusedMetricEngine::compile(&initial_plan, bindings.clone())?;
        Ok(Self {
            active: ActiveGeneration {
                id: GenerationId(1),
                plan: initial_plan,
                engine,
            },
            pending_cut: None,
            last_known_good: None,
            bindings,
            epoch: 1,
            next_gen_id: GenerationId(2),
            max_observed_ts: 0,
        })
    }

    /// Returns the currently active generation ID.
    pub fn active_generation(&self) -> GenerationId {
        self.active.id
    }

    /// Returns the current transition epoch.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Returns the scheduled cut timestamp if a stateful cut is currently pending.
    pub fn pending_cut_timestamp(&self) -> Option<u64> {
        self.pending_cut.as_ref().map(|c| c.cut_timestamp_secs)
    }

    /// Returns a reference to the active compiled engine.
    pub fn active_engine(&self) -> &FusedMetricEngine {
        &self.active.engine
    }

    /// Snapshots retained contexts across all stateful aggregate operators in the active generation (and any staged
    /// generation if it has already admitted metrics).
    pub fn snapshot_contexts(&self) -> Vec<saluki_transform_kernels::aggregate::AggregateContextSnapshotEntry> {
        let mut out = self.active.engine.snapshot_contexts();
        if let Some(pending) = &self.pending_cut {
            out.extend(pending.next.engine.snapshot_contexts());
        }
        out
    }

    /// Returns whether either the active or pending generation holds buffered stateful metrics.
    pub fn has_buffered_state(&self) -> bool {
        self.active.engine.has_buffered_state()
            || self
                .pending_cut
                .as_ref()
                .is_some_and(|c| c.next.engine.has_buffered_state())
    }

    /// Returns the total number of stateful operators in the active generation (or pending cut).
    pub fn has_stateful_operators(&self) -> bool {
        self.active.engine.stateful_count() > 0
            || self
                .pending_cut
                .as_ref()
                .is_some_and(|c| c.next.engine.stateful_count() > 0)
    }

    /// Updates runtime bindings on both the active generation and any staged cut generation.
    pub fn set_bindings(&mut self, bindings: RuntimeBindings) {
        self.bindings = bindings.clone();
        self.active.engine.set_bindings(bindings.clone());
        if let Some(pending) = self.pending_cut.as_mut() {
            pending.next.engine.set_bindings(bindings);
        }
    }

    /// Installs `new_plan` at `now_secs`.
    ///
    /// Stateless-only changes switch atomically in place while transferring all unchanged stateful cores.
    /// Stateful parameter changes (or optimizer pruning of an active stateful node) schedule an exact cut at the next
    /// shared bucket boundary. If compilation or boundary calculation fails, the active generation and any previously
    /// staged cut remain untouched.
    pub fn install(&mut self, new_plan: ValidatedPlan, now_secs: u64) -> Result<InstallOutcome, GenericError> {
        let mut diff = diff_plans(&self.active.plan, &new_plan);
        let mut new_engine = FusedMetricEngine::compile(&new_plan, self.bindings.clone())?;

        // Reconcile `unchanged_stateful` against the compiled (post-optimization) stateful set: if `optimize_plan`
        // pruned a previously active stateful node (for example, an upstream `RouteFilter` became always-dropping), force a
        // cut so the retiring generation drains its buffered state instead of silently dropping it.
        let active_compiled = self.active.engine.stateful_window_widths();
        let new_compiled = new_engine.stateful_window_widths();
        let pruned_or_materialized: Vec<NodeId> = diff
            .unchanged_stateful
            .iter()
            .filter(|id| active_compiled.contains_key(*id) != new_compiled.contains_key(*id))
            .cloned()
            .collect();
        for id in pruned_or_materialized {
            diff.unchanged_stateful.remove(&id);
            diff.changed_stateful.insert(id);
        }

        if !diff.requires_cut() {
            // Compilation succeeded; cancel any unreached previous pending cut and swap atomically.
            self.pending_cut = None;
            let new_id = self.next_gen_id;
            self.next_gen_id = self.next_gen_id.next();

            let transferred = self.active.engine.take_stateful_cores(&diff.unchanged_stateful);
            let reused_stateful_nodes = new_engine.restore_stateful_cores(transferred);

            let previous = std::mem::replace(
                &mut self.active,
                ActiveGeneration {
                    id: new_id,
                    plan: new_plan,
                    engine: new_engine,
                },
            );
            self.last_known_good = Some(previous.plan);
            self.epoch = self.epoch.saturating_add(1);

            return Ok(InstallOutcome::SwitchedImmediately {
                generation: new_id,
                reused_stateful_nodes,
            });
        }

        // Compute the shared bucket boundary across ALL stateful windows in both generations so that every upstream
        // and downstream stateful operator closes cleanly at `cut_timestamp_secs` (even in chained multi-aggregate
        // DAGs), and clamp against `max_observed_ts` (both admitted and flushed timestamps) so backward clock skew can
        // never place `t_cut` behind an already-admitted or already-flushed bucket.
        let mut widths: Vec<u64> = active_compiled.into_values().collect();
        widths.extend(new_compiled.into_values());
        let cut_timestamp_secs = compute_shared_cut_boundary(&widths, now_secs.max(self.max_observed_ts))?;

        // Stage the cut without overwriting `last_known_good`; `last_known_good` updates when the cut activates in
        // `complete_cut` so rolling back before `t_cut` restores the true previous active plan.
        let new_id = self.next_gen_id;
        self.next_gen_id = self.next_gen_id.next();
        self.pending_cut = Some(PendingCut {
            cut_timestamp_secs,
            unchanged_stateful: diff.unchanged_stateful,
            next: ActiveGeneration {
                id: new_id,
                plan: new_plan,
                engine: new_engine,
            },
        });

        Ok(InstallOutcome::ScheduledCut {
            generation: new_id,
            cut_timestamp_secs,
        })
    }

    /// Rolls back to the last-known-good plan using the same atomic/cut transition rules.
    pub fn rollback(&mut self, now_secs: u64) -> Result<InstallOutcome, GenericError> {
        let Some(lkg) = self.last_known_good.clone() else {
            return Err(generic_error!("no last-known-good plan available for rollback"));
        };
        self.install(lkg, now_secs)
    }

    /// Admits and processes a batch on `stream` at `timestamp_secs`, returning its [`AdmissionStamp`].
    ///
    /// Admission timestamps are clamped monotonically against `max_observed_ts` so backward wall-clock jumps cannot
    /// bucket post-cut samples behind `cut_timestamp_secs`. If a stateful cut is pending and the effective timestamp
    /// reaches `cut_timestamp_secs`, the cut completes atomically before this batch executes on the new generation.
    pub fn ingest(
        &mut self, stream: &str, timestamp_secs: u64, metrics: impl IntoIterator<Item = Metric>,
        emit: impl FnMut(&str, Metric),
    ) -> Result<AdmissionStamp, GenericError> {
        self.ingest_with_fallback(stream, None, timestamp_secs, metrics, emit)
    }

    /// Admits and processes a batch on `preferred_stream`, falling back to `fallback_stream` if the post-cut active
    /// generation does not declare `preferred_stream`.
    ///
    /// Completing any reached cut *before* stream lookup ensures boundary batches always route against the post-cut
    /// generation's declared stream set.
    pub fn ingest_with_fallback(
        &mut self, preferred_stream: &str, fallback_stream: Option<&str>, timestamp_secs: u64,
        metrics: impl IntoIterator<Item = Metric>, mut emit: impl FnMut(&str, Metric),
    ) -> Result<AdmissionStamp, GenericError> {
        let effective_ts = timestamp_secs.max(self.max_observed_ts);
        if let Some(cut_ts) = self.pending_cut_timestamp() {
            if effective_ts >= cut_ts {
                self.complete_cut(cut_ts, &mut emit);
            }
        }

        let stream_idx = self
            .active
            .engine
            .stream_index(preferred_stream)
            .or_else(|| fallback_stream.and_then(|fb| self.active.engine.stream_index(fb)))
            .ok_or_else(|| generic_error!("active generation does not declare stream `{preferred_stream}`"))?;
        let target_names = self.active.engine.target_names().to_vec();

        self.max_observed_ts = effective_ts;
        self.active
            .engine
            .ingest(stream_idx, effective_ts, metrics, |t_idx, metric| {
                emit(&target_names[t_idx], metric);
            });

        Ok(AdmissionStamp {
            timestamp_secs: effective_ts,
            epoch: self.epoch,
            generation: self.active.id,
        })
    }

    /// Flushes stateful operators at `current_time_secs` (or drains the active generation on `shutdown`).
    pub fn flush(&mut self, current_time_secs: u64, shutdown: bool, mut emit: impl FnMut(&str, Metric)) {
        let effective_ts = current_time_secs.max(self.max_observed_ts);
        if let Some(cut_ts) = self.pending_cut_timestamp() {
            if effective_ts >= cut_ts {
                self.complete_cut(cut_ts, &mut emit);
            } else if shutdown {
                // Shutdown arrived before the scheduled cut boundary; discard the unreached staged generation and
                // drain only the active generation at `effective_ts`.
                self.pending_cut = None;
            }
        }

        self.max_observed_ts = effective_ts;
        let target_names = self.active.engine.target_names().to_vec();
        self.active.engine.flush(effective_ts, shutdown, |t_idx, metric| {
            emit(&target_names[t_idx], metric);
        });
    }

    fn complete_cut(&mut self, cut_timestamp_secs: u64, emit: &mut impl FnMut(&str, Metric)) {
        let Some(mut pending) = self.pending_cut.take() else {
            return;
        };

        // Drain ALL remaining points (including any forward-skewed pre-stamped points >= `cut_timestamp_secs`) from
        // the retiring generation FIRST, so upstream aggregates flush through any unchanged downstream aggregates
        // before state is transferred and zero buffered points are dropped on retirement.
        if self.active.engine.has_buffered_state() {
            let old_targets = self.active.engine.target_names().to_vec();
            self.active.engine.drain_all(cut_timestamp_secs, |t_idx, metric| {
                emit(&old_targets[t_idx], metric);
            });
        }

        // Transfer any remaining state (such as idle counter keep-alive entries) from unchanged stateful nodes.
        if !pending.unchanged_stateful.is_empty() {
            let transferred = self.active.engine.take_stateful_cores(&pending.unchanged_stateful);
            pending.next.engine.restore_stateful_cores(transferred);
        }

        let previous = std::mem::replace(&mut self.active, pending.next);
        self.last_known_good = Some(previous.plan);
        self.epoch = self.epoch.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use saluki_core::data_model::event::metric::{Metric, MetricValues};
    use saluki_transform_kernels::filterlist::MetricNameFilter;

    use super::*;
    use crate::{
        test_plans::{build_test_plan, TestPlanSpec, STREAM_INGRESS as STREAM_DOGSTATSD, TARGET_PRIMARY},
        validate::validate_plan,
    };

    fn plan_with_window_expiry_and_filter(
        window_secs: u64, counter_expiry_secs: u64, blocked: &[&str],
    ) -> ValidatedPlan {
        let spec = TestPlanSpec {
            window_secs,
            counter_expiry_secs,
            metric_filter: MetricNameFilter {
                values: blocked.iter().map(|s| s.to_string()).collect(),
                match_prefix: false,
                prefix_rules: vec![],
            },
            ..TestPlanSpec::default()
        };
        validate_plan(&build_test_plan(&spec)).unwrap()
    }

    fn plan_with_window_and_filter(window_secs: u64, blocked: &[&str]) -> ValidatedPlan {
        plan_with_window_expiry_and_filter(window_secs, 0, blocked)
    }

    fn sum_rate_counts(metrics: &[Metric], name: &str) -> f64 {
        metrics
            .iter()
            .filter(|m| m.context().name() == name)
            .map(|m| match m.values() {
                MetricValues::Rate(points, _) => points.into_iter().map(|(_, v)| v).sum::<f64>(),
                _ => 0.0,
            })
            .sum()
    }

    #[test]
    fn stateless_reload_switches_atomically_and_preserves_inflight_aggregate_state() {
        let mut mgr = GenerationManager::new(plan_with_window_and_filter(10, &[]), RuntimeBindings::default()).unwrap();

        // Admit a counter into bucket [10, 20) in generation 1.
        let mut emitted = Vec::new();
        let s1 = mgr
            .ingest(STREAM_DOGSTATSD, 12, vec![Metric::counter("hits", 3.0)], |t, m| {
                if t == TARGET_PRIMARY {
                    emitted.push(m);
                }
            })
            .unwrap();
        assert_eq!(s1.generation, GenerationId(1));

        // Install a stateless filterlist update (block `noise`) mid-bucket at t=15.
        let outcome = mgr.install(plan_with_window_and_filter(10, &["noise"]), 15).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::SwitchedImmediately {
                generation: GenerationId(2),
                reused_stateful_nodes: 1,
            }
        );

        // Admit another `hits` sample and a newly blocked `noise` sample in generation 2 (still bucket [10, 20)).
        let s2 = mgr
            .ingest(
                STREAM_DOGSTATSD,
                16,
                vec![Metric::counter("hits", 7.0), Metric::counter("noise", 99.0)],
                |t, m| {
                    if t == TARGET_PRIMARY {
                        emitted.push(m);
                    }
                },
            )
            .unwrap();
        assert_eq!(s2.generation, GenerationId(2));

        // Flush at t=20: `hits` equals 3.0 + 7.0 = 10.0 (zero loss across reload!), `noise` was dropped.
        mgr.flush(20, false, |t, m| {
            if t == TARGET_PRIMARY {
                emitted.push(m);
            }
        });
        assert_eq!(sum_rate_counts(&emitted, "hits"), 10.0);
        assert_eq!(sum_rate_counts(&emitted, "noise"), 0.0);
    }

    #[test]
    fn stateful_window_change_executes_exact_lcm_cut_with_zero_loss_or_duplication() {
        // Start with a 10-second aggregation window.
        let mut mgr = GenerationManager::new(plan_with_window_and_filter(10, &[]), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();

        // Admit samples into [10, 20).
        mgr.ingest(STREAM_DOGSTATSD, 12, vec![Metric::counter("req", 2.0)], |t, m| {
            if t == TARGET_PRIMARY {
                emitted.push(m);
            }
        })
        .unwrap();

        // Request a stateful change to a 15-second window at t=14 -> LCM(10, 15) = 30, so `t_cut` = 30.
        let outcome = mgr.install(plan_with_window_and_filter(15, &[]), 14).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 30,
            }
        );

        // Continue admitting samples across [10, 20), [20, 30), and then into [30, 45) across the exact cut at t=30.
        let timeline = [
            (18, 3.0, GenerationId(1)),
            (22, 5.0, GenerationId(1)),
            (29, 7.0, GenerationId(1)),
            (30, 11.0, GenerationId(2)), // exact cut boundary -> generation 2 takes over.
            (35, 13.0, GenerationId(2)),
            (44, 17.0, GenerationId(2)),
        ];

        for (ts, val, expected_gen) in timeline {
            let stamp = mgr
                .ingest(STREAM_DOGSTATSD, ts, vec![Metric::counter("req", val)], |t, m| {
                    if t == TARGET_PRIMARY {
                        emitted.push(m);
                    }
                })
                .unwrap();
            assert_eq!(stamp.generation, expected_gen, "wrong generation at t={ts}");
        }

        // Flush at t=45 closes [30, 45) on generation 2.
        mgr.flush(45, false, |t, m| {
            if t == TARGET_PRIMARY {
                emitted.push(m);
            }
        });

        // Total admitted across the cut: 2 + 3 + 5 + 7 + 11 + 13 + 17 = 58.0.
        // Zero loss, zero duplication.
        assert_eq!(sum_rate_counts(&emitted, "req"), 58.0);

        // Verify exact bucket intervals: pre-cut rates have 10-second interval, post-cut rate has 15-second interval.
        let mut intervals: Vec<u64> = emitted
            .iter()
            .filter_map(|m| match m.values() {
                MetricValues::Rate(_, d) => Some(d.as_secs()),
                _ => None,
            })
            .collect();
        intervals.sort();
        assert_eq!(intervals, vec![10, 15]);
    }

    #[test]
    fn rollback_restores_last_known_good_plan() {
        let mut mgr = GenerationManager::new(plan_with_window_and_filter(10, &[]), RuntimeBindings::default()).unwrap();
        mgr.install(plan_with_window_and_filter(10, &["blocked"]), 10).unwrap();
        assert_eq!(mgr.active_generation(), GenerationId(2));

        let rolled_back = mgr.rollback(12).unwrap();
        assert_eq!(
            rolled_back,
            InstallOutcome::SwitchedImmediately {
                generation: GenerationId(3),
                reused_stateful_nodes: 1,
            }
        );

        let mut emitted = Vec::new();
        mgr.ingest(STREAM_DOGSTATSD, 12, vec![Metric::counter("blocked", 4.0)], |t, m| {
            if t == TARGET_PRIMARY {
                emitted.push(m);
            }
        })
        .unwrap();
        mgr.flush(20, false, |t, m| {
            if t == TARGET_PRIMARY {
                emitted.push(m);
            }
        });
        assert_eq!(sum_rate_counts(&emitted, "blocked"), 4.0);
    }

    #[test]
    fn chained_two_aggregate_cut_preserves_every_sample_when_upstream_window_changes() {
        use saluki_transform_kernels::histogram::HistogramConfiguration;

        use crate::ir::MetricPlan;

        let make_chained = |w1: u64, w2: u64| {
            let plan = MetricPlan::builder()
                .node(
                    "in",
                    Op::Source {
                        stream: STREAM_DOGSTATSD.to_string(),
                    },
                )
                .node(
                    "agg1",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(w1).unwrap(),
                        context_limit: 100,
                        counter_expiry_secs: 0,
                        flush_open_windows: true,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node(
                    "agg2",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(w2).unwrap(),
                        context_limit: 100,
                        counter_expiry_secs: 0,
                        flush_open_windows: true,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node(
                    "out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("in", "agg1")
                .edge("agg1", "agg2")
                .edge("agg2", "out")
                .build();
            validate_plan(&plan).unwrap()
        };

        // Start with 10-second -> 60-second chained aggregates; change only upstream agg1 to 15-second while agg2 stays 60-second.
        let mut mgr = GenerationManager::new(make_chained(10, 60), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();

        mgr.ingest(STREAM_DOGSTATSD, 12, vec![Metric::gauge("temp", 10.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();

        // Cut boundary must align with ALL stateful windows: lcm(10, 15, 60) = 60.
        let outcome = mgr.install(make_chained(15, 60), 15).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 60,
            }
        );

        // Admit another sample into [20, 30) on gen 1, then cross the cut at t=65 on gen 2.
        mgr.ingest(STREAM_DOGSTATSD, 25, vec![Metric::gauge("temp", 20.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();
        let post_cut = mgr
            .ingest(STREAM_DOGSTATSD, 65, vec![Metric::gauge("temp", 30.0)], |_, m| {
                emitted.push(m)
            })
            .unwrap();
        assert_eq!(post_cut.generation, GenerationId(2));

        // Gen 1's [0, 60) roll-up must have drained cleanly at the cut.
        assert_eq!(emitted.len(), 1);

        // Flush at t=120 closes [60, 120) on gen 2.
        mgr.flush(120, false, |_, m| emitted.push(m));
        assert_eq!(emitted.len(), 2);
    }

    #[test]
    fn backward_clock_skew_before_install_never_cuts_behind_admitted_buckets() {
        let mut mgr = GenerationManager::new(plan_with_window_and_filter(10, &[]), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();

        // Admit a sample at t=55.
        mgr.ingest(STREAM_DOGSTATSD, 55, vec![Metric::counter("req", 5.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();

        // Clock jumps backward to t=20 when installing a 15-second window; cut must still be > 55 -> lcm(10,15)=30 -> 60.
        let outcome = mgr.install(plan_with_window_and_filter(15, &[]), 20).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 60,
            }
        );

        // At t=60, gen 1 flushes [50, 60) with exact value 5.0 and gen 2 accepts t=62 with value 8.0.
        mgr.ingest(STREAM_DOGSTATSD, 62, vec![Metric::counter("req", 8.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();
        mgr.flush(75, false, |_, m| emitted.push(m));
        assert_eq!(sum_rate_counts(&emitted, "req"), 13.0);
    }

    #[test]
    fn diff_plans_detects_rewired_stateful_graph_position() {
        use saluki_transform_kernels::histogram::HistogramConfiguration;

        use crate::ir::MetricPlan;

        let make_agg = |w: u64| Op::Aggregate {
            window_duration_secs: NonZeroU64::new(w).unwrap(),
            context_limit: 100,
            counter_expiry_secs: 0,
            flush_open_windows: true,
            histogram: HistogramConfiguration::default(),
        };

        // Plan A: chained agg1 -> agg2 (agg2 has an upstream aggregate).
        let chained = validate_plan(
            &MetricPlan::builder()
                .node(
                    "in",
                    Op::Source {
                        stream: STREAM_DOGSTATSD.to_string(),
                    },
                )
                .node("agg1", make_agg(10))
                .node("agg2", make_agg(10))
                .node(
                    "out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("in", "agg1")
                .edge("agg1", "agg2")
                .edge("agg2", "out")
                .build(),
        )
        .unwrap();

        // Plan B: reversed order agg2 -> agg1 (same node IDs and Op parameters, different stateful graph positions).
        let reversed = validate_plan(
            &MetricPlan::builder()
                .node(
                    "in",
                    Op::Source {
                        stream: STREAM_DOGSTATSD.to_string(),
                    },
                )
                .node("agg1", make_agg(10))
                .node("agg2", make_agg(10))
                .node(
                    "out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("in", "agg2")
                .edge("agg2", "agg1")
                .edge("agg1", "out")
                .build(),
        )
        .unwrap();

        let diff = diff_plans(&chained, &reversed);
        assert!(
            diff.requires_cut(),
            "rewiring stateful graph position must require a cut"
        );
        assert!(diff.changed_stateful.contains(&NodeId::from("agg1")));
        assert!(diff.changed_stateful.contains(&NodeId::from("agg2")));
    }

    #[test]
    fn superseding_pending_cut_before_boundary_replaces_staged_plan_cleanly() {
        let mut mgr = GenerationManager::new(plan_with_window_and_filter(10, &[]), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();

        mgr.ingest(STREAM_DOGSTATSD, 12, vec![Metric::counter("req", 4.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();

        // Stage cut to 15-second window at t=14 -> lcm(10, 15) = 30.
        assert_eq!(
            mgr.install(plan_with_window_and_filter(15, &[]), 14).unwrap(),
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 30,
            }
        );

        // Before t=30, supersede with a 20-second window at t=16 -> lcm(10, 20) = 20.
        assert_eq!(
            mgr.install(plan_with_window_and_filter(20, &[]), 16).unwrap(),
            InstallOutcome::ScheduledCut {
                generation: GenerationId(3),
                cut_timestamp_secs: 20,
            }
        );

        // At t=22, generation 3 activates (generation 2 was never activated).
        let stamp = mgr
            .ingest(STREAM_DOGSTATSD, 22, vec![Metric::counter("req", 6.0)], |_, m| {
                emitted.push(m)
            })
            .unwrap();
        assert_eq!(stamp.generation, GenerationId(3));

        mgr.flush(40, false, |_, m| emitted.push(m));
        assert_eq!(sum_rate_counts(&emitted, "req"), 10.0);
    }

    #[test]
    fn canceling_pending_cut_with_stateless_reload_preserves_state() {
        let mut mgr = GenerationManager::new(plan_with_window_and_filter(10, &[]), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();

        mgr.ingest(STREAM_DOGSTATSD, 12, vec![Metric::counter("req", 5.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();

        // Schedule a stateful cut to 15-second window (`t_cut` = 30).
        assert_eq!(
            mgr.install(plan_with_window_and_filter(15, &[]), 14).unwrap(),
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 30,
            }
        );

        // Before t=30, install a stateless-only change against the active 10-second window -> cancels pending cut
        // and transfers in-flight state atomically.
        assert_eq!(
            mgr.install(plan_with_window_and_filter(10, &["noise"]), 15).unwrap(),
            InstallOutcome::SwitchedImmediately {
                generation: GenerationId(3),
                reused_stateful_nodes: 1,
            }
        );
        assert_eq!(mgr.pending_cut_timestamp(), None);

        mgr.ingest(
            STREAM_DOGSTATSD,
            16,
            vec![Metric::counter("req", 7.0), Metric::counter("noise", 99.0)],
            |_, m| emitted.push(m),
        )
        .unwrap();
        mgr.flush(20, false, |_, m| emitted.push(m));
        assert_eq!(sum_rate_counts(&emitted, "req"), 12.0);
        assert_eq!(sum_rate_counts(&emitted, "noise"), 0.0);
    }

    #[test]
    fn shutdown_before_pending_cut_drains_old_generation_without_activating_new() {
        let mut mgr = GenerationManager::new(plan_with_window_and_filter(10, &[]), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();

        mgr.ingest(STREAM_DOGSTATSD, 12, vec![Metric::counter("req", 9.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();

        // Schedule a cut at t=30.
        assert_eq!(
            mgr.install(plan_with_window_and_filter(15, &[]), 14).unwrap(),
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 30,
            }
        );

        // Shutdown arrives at t=18 (before t_cut=30).
        mgr.flush(18, true, |_, m| emitted.push(m));

        // Unreached generation 2 must NOT have been activated; old generation drained cleanly with exact total 9.0.
        assert_eq!(mgr.active_generation(), GenerationId(1));
        assert_eq!(mgr.pending_cut_timestamp(), None);
        assert_eq!(sum_rate_counts(&emitted, "req"), 9.0);
    }

    #[test]
    fn stateless_reload_pruning_stateful_node_forces_cut_and_preserves_buffered_metrics() {
        use saluki_transform_kernels::histogram::HistogramConfiguration;

        use crate::ir::{MetricPlan, RouteFilterKind};

        let make_plan = |allowlist: Vec<String>| {
            let plan = MetricPlan::builder()
                .node(
                    "in",
                    Op::Source {
                        stream: STREAM_DOGSTATSD.to_string(),
                    },
                )
                .node(
                    "gate",
                    Op::RouteFilter {
                        kind: RouteFilterKind::Allowlist {
                            names: allowlist,
                            prefixes: vec![],
                        },
                    },
                )
                .node(
                    "agg",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(10).unwrap(),
                        context_limit: 100,
                        counter_expiry_secs: 0,
                        flush_open_windows: true,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node(
                    "out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("in", "gate")
                .edge("gate", "agg")
                .edge("agg", "out")
                .build();
            validate_plan(&plan).unwrap()
        };

        let mut mgr = GenerationManager::new(make_plan(vec!["a".to_string()]), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();
        mgr.ingest(STREAM_DOGSTATSD, 12, vec![Metric::counter("a", 5.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();

        // Reload with an empty allowlist: `optimize_plan` prunes `agg`, so `install` must force a cut at t=20
        // rather than silently dropping `agg`'s buffered state.
        let outcome = mgr.install(make_plan(vec![]), 15).unwrap();
        assert_eq!(
            outcome,
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 20,
            }
        );

        mgr.flush(20, false, |_, m| emitted.push(m));
        assert_eq!(sum_rate_counts(&emitted, "a"), 5.0);
    }

    #[test]
    fn backward_clock_skew_on_ingest_and_flush_never_overlaps_buckets() {
        let mut mgr = GenerationManager::new(plan_with_window_and_filter(10, &[]), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();

        mgr.ingest(STREAM_DOGSTATSD, 25, vec![Metric::counter("req", 3.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();
        assert_eq!(
            mgr.install(plan_with_window_and_filter(15, &[]), 26).unwrap(),
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 30,
            }
        );

        // Complete cut at t=30 -> Gen 1 flushes [20, 30), Gen 2 activates.
        mgr.flush(30, false, |_, m| emitted.push(m));

        // NTP wall-clock jumps backward to t=28 on ingest and t=29 on flush: must clamp monotonically to 30.
        let stamp = mgr
            .ingest(STREAM_DOGSTATSD, 28, vec![Metric::counter("req", 7.0)], |_, m| {
                emitted.push(m)
            })
            .unwrap();
        assert_eq!(stamp.timestamp_secs, 30);
        mgr.flush(29, false, |_, m| emitted.push(m));
        mgr.flush(45, false, |_, m| emitted.push(m));

        assert_eq!(sum_rate_counts(&emitted, "req"), 10.0);
        let mut intervals: Vec<(u64, u64)> = emitted
            .iter()
            .filter_map(|m| match m.values() {
                MetricValues::Rate(points, d) => points
                    .into_iter()
                    .next()
                    .and_then(|(ts, _)| ts.map(|t| (t.get(), t.get() + d.as_secs()))),
                _ => None,
            })
            .collect();
        intervals.sort_unstable();
        assert_eq!(intervals, vec![(20, 30), (30, 45)]);
    }

    #[test]
    fn forward_skewed_timestamped_metric_preserved_across_stateful_cut() {
        use saluki_transform_kernels::histogram::HistogramConfiguration;

        use crate::ir::MetricPlan;

        let make_plan = |window: u64| {
            let plan = MetricPlan::builder()
                .node(
                    "in",
                    Op::Source {
                        stream: STREAM_DOGSTATSD.to_string(),
                    },
                )
                .node(
                    "agg",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(window).unwrap(),
                        context_limit: 100,
                        counter_expiry_secs: 0,
                        flush_open_windows: false,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node(
                    "out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("in", "agg")
                .edge("agg", "out")
                .build();
            validate_plan(&plan).unwrap()
        };

        let mut mgr = GenerationManager::new(make_plan(10), RuntimeBindings::default()).unwrap();
        let mut emitted = Vec::new();

        // Schedule cut at t=30.
        assert_eq!(
            mgr.install(make_plan(15), 25).unwrap(),
            InstallOutcome::ScheduledCut {
                generation: GenerationId(2),
                cut_timestamp_secs: 30,
            }
        );

        // Producer with 1-second forward clock skew sends explicit timestamp 30 at admission time 29.
        mgr.ingest(STREAM_DOGSTATSD, 29, vec![Metric::counter("req", (30, 5.0))], |_, m| {
            emitted.push(m)
        })
        .unwrap();

        // At t=30, retiring Gen 1 must drain even the forward-skewed point instead of dropping it.
        mgr.flush(30, false, |_, m| emitted.push(m));
        let drained_total: f64 = emitted
            .iter()
            .filter(|m| m.context().name() == "req")
            .map(|m| match m.values() {
                MetricValues::Rate(points, _) | MetricValues::Counter(points) => {
                    points.into_iter().map(|(_, v)| v).sum::<f64>()
                }
                _ => 0.0,
            })
            .sum();
        assert_eq!(drained_total, 5.0);
    }

    #[test]
    fn diff_plans_detects_parallel_stream_swap_and_three_stage_rewire() {
        use saluki_transform_kernels::histogram::HistogramConfiguration;

        use crate::ir::MetricPlan;

        let make_agg = |w: u64| Op::Aggregate {
            window_duration_secs: NonZeroU64::new(w).unwrap(),
            context_limit: 100,
            counter_expiry_secs: 0,
            flush_open_windows: true,
            histogram: HistogramConfiguration::default(),
        };

        // Parallel stream swap: src_a->agg1->out_a / src_b->agg2->out_b swapped to src_a->agg2->out_b / src_b->agg1->out_a.
        let parallel_a = validate_plan(
            &MetricPlan::builder()
                .node(
                    "src_a",
                    Op::Source {
                        stream: "a".to_string(),
                    },
                )
                .node(
                    "src_b",
                    Op::Source {
                        stream: "b".to_string(),
                    },
                )
                .node("agg1", make_agg(10))
                .node("agg2", make_agg(10))
                .node(
                    "out_a",
                    Op::Emit {
                        target: "out_a".to_string(),
                    },
                )
                .node(
                    "out_b",
                    Op::Emit {
                        target: "out_b".to_string(),
                    },
                )
                .edge("src_a", "agg1")
                .edge("agg1", "out_a")
                .edge("src_b", "agg2")
                .edge("agg2", "out_b")
                .build(),
        )
        .unwrap();
        let parallel_b = validate_plan(
            &MetricPlan::builder()
                .node(
                    "src_a",
                    Op::Source {
                        stream: "a".to_string(),
                    },
                )
                .node(
                    "src_b",
                    Op::Source {
                        stream: "b".to_string(),
                    },
                )
                .node("agg1", make_agg(10))
                .node("agg2", make_agg(10))
                .node(
                    "out_a",
                    Op::Emit {
                        target: "out_a".to_string(),
                    },
                )
                .node(
                    "out_b",
                    Op::Emit {
                        target: "out_b".to_string(),
                    },
                )
                .edge("src_a", "agg2")
                .edge("agg2", "out_b")
                .edge("src_b", "agg1")
                .edge("agg1", "out_a")
                .build(),
        )
        .unwrap();
        let parallel_diff = diff_plans(&parallel_a, &parallel_b);
        assert!(parallel_diff.requires_cut(), "parallel stream swap must require a cut");

        // 3-stage rewire: agg1 -> agg2 -> agg3 vs agg1 -> agg3 -> agg2.
        let three_a = validate_plan(
            &MetricPlan::builder()
                .node(
                    "in",
                    Op::Source {
                        stream: STREAM_DOGSTATSD.to_string(),
                    },
                )
                .node("agg1", make_agg(10))
                .node("agg2", make_agg(30))
                .node("agg3", make_agg(30))
                .node(
                    "out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("in", "agg1")
                .edge("agg1", "agg2")
                .edge("agg2", "agg3")
                .edge("agg3", "out")
                .build(),
        )
        .unwrap();
        let three_b = validate_plan(
            &MetricPlan::builder()
                .node(
                    "in",
                    Op::Source {
                        stream: STREAM_DOGSTATSD.to_string(),
                    },
                )
                .node("agg1", make_agg(10))
                .node("agg2", make_agg(30))
                .node("agg3", make_agg(30))
                .node(
                    "out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("in", "agg1")
                .edge("agg1", "agg3")
                .edge("agg3", "agg2")
                .edge("agg2", "out")
                .build(),
        )
        .unwrap();
        let three_diff = diff_plans(&three_a, &three_b);
        assert!(three_diff.requires_cut(), "3-stage rewire must require a cut");
    }

    #[test]
    fn staging_cut_preserves_last_known_good_for_pre_cut_rollback() {
        // Plan A (allow all) -> stateless install Plan B (block "x") -> stage stateful cut Plan C (W=15).
        // Rolling back before `t_cut` must restore Plan A (not Plan B).
        let plan_a = plan_with_window_and_filter(10, &[]);
        let plan_b = plan_with_window_and_filter(10, &["x"]);
        let plan_c = plan_with_window_and_filter(15, &["x"]);

        let mut mgr = GenerationManager::new(plan_a, RuntimeBindings::default()).unwrap();
        mgr.install(plan_b, 10).unwrap();
        assert_eq!(
            mgr.install(plan_c, 12).unwrap(),
            InstallOutcome::ScheduledCut {
                generation: GenerationId(3),
                cut_timestamp_secs: 30,
            }
        );

        // Rollback at t=14 before `t_cut`=30 must restore Plan A (allowing "x") atomically.
        assert_eq!(
            mgr.rollback(14).unwrap(),
            InstallOutcome::SwitchedImmediately {
                generation: GenerationId(4),
                reused_stateful_nodes: 1,
            }
        );

        let mut emitted = Vec::new();
        mgr.ingest(STREAM_DOGSTATSD, 15, vec![Metric::counter("x", 4.0)], |_, m| {
            emitted.push(m)
        })
        .unwrap();
        mgr.flush(20, false, |_, m| emitted.push(m));
        assert_eq!(sum_rate_counts(&emitted, "x"), 4.0);
    }

    #[test]
    fn compute_shared_cut_boundary_rejects_overflow() {
        assert!(compute_shared_cut_boundary(&[u64::MAX - 1, u64::MAX - 2], 10).is_err());
        assert!(compute_shared_cut_boundary(&[10], u64::MAX).is_err());
    }

    mod dst_generations {
        use proptest::prelude::*;
        use saluki_transform_kernels::histogram::HistogramConfiguration;

        use super::*;
        use crate::ir::MetricPlan;

        #[derive(Clone, Debug)]
        enum DstAction {
            IngestCounter {
                dt: u64,
                value: u16,
                clock_skew_back: u64,
            },
            IngestToggledCounter {
                dt: u64,
                value: u16,
                clock_skew_back: u64,
            },
            IngestDistribution {
                dt: u64,
                value: u16,
                clock_skew_back: u64,
            },
            IngestGauge {
                dt: u64,
                value: u16,
                clock_skew_back: u64,
            },
            IngestSet {
                dt: u64,
                member_id: u8,
                clock_skew_back: u64,
            },
            Flush {
                dt: u64,
                clock_skew_back: u64,
            },
            StatelessReload {
                dt: u64,
                block_toggled: bool,
            },
            WindowCut {
                dt: u64,
                new_window: u64,
                clock_skew_back: u64,
            },
            Rollback {
                dt: u64,
            },
        }

        fn skew_strategy() -> impl Strategy<Value = u64> {
            prop_oneof![5 => Just(0u64), 1 => Just(3u64), 1 => Just(25u64)]
        }

        fn dst_action_strategy() -> impl Strategy<Value = DstAction> {
            prop_oneof![
                4 => (0u64..8, 1u16..50, skew_strategy()).prop_map(|(dt, value, clock_skew_back)| DstAction::IngestCounter { dt, value, clock_skew_back }),
                3 => (0u64..8, 1u16..50, skew_strategy()).prop_map(|(dt, value, clock_skew_back)| DstAction::IngestToggledCounter { dt, value, clock_skew_back }),
                3 => (0u64..8, 1u16..50, skew_strategy()).prop_map(|(dt, value, clock_skew_back)| DstAction::IngestDistribution { dt, value, clock_skew_back }),
                2 => (0u64..8, 1u16..50, skew_strategy()).prop_map(|(dt, value, clock_skew_back)| DstAction::IngestGauge { dt, value, clock_skew_back }),
                2 => (0u64..8, 0u8..8, skew_strategy()).prop_map(|(dt, member_id, clock_skew_back)| DstAction::IngestSet { dt, member_id, clock_skew_back }),
                3 => (1u64..15, skew_strategy()).prop_map(|(dt, clock_skew_back)| DstAction::Flush { dt, clock_skew_back }),
                2 => (0u64..5, any::<bool>()).prop_map(|(dt, block_toggled)| DstAction::StatelessReload { dt, block_toggled }),
                2 => (
                    0u64..5,
                    prop_oneof![
                        Just(5u64),
                        Just(10u64),
                        Just(12u64),
                        Just(15u64),
                        Just(20u64),
                        Just(30u64)
                    ],
                    skew_strategy()
                )
                    .prop_map(|(dt, new_window, clock_skew_back)| DstAction::WindowCut {
                        dt,
                        new_window,
                        clock_skew_back,
                    }),
                1 => (0u64..5).prop_map(|dt| DstAction::Rollback { dt }),
            ]
        }

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        struct PlanCfg {
            window: u64,
            block_toggled: bool,
        }

        /// Independent per-bucket shadow oracle verifying formal invariants P1–P6 without copying `GenerationManager`'s
        /// transition decisions.
        struct IndependentBucketOracle {
            active: PlanCfg,
            staged: Option<(u64, PlanCfg)>,
            lkg: Option<PlanCfg>,
            max_observed_ts: u64,
            last_epoch: u64,
            last_gen: GenerationId,
            expected_req_buckets: BTreeMap<(u64, u64), f64>,
            expected_toggled_buckets: BTreeMap<(u64, u64), f64>,
            expected_dist_buckets: BTreeMap<(u64, u64), (u64, f64)>,
            expected_gauge_buckets: BTreeMap<(u64, u64), f64>,
            expected_set_buckets: BTreeMap<(u64, u64), BTreeSet<u8>>,
        }

        impl IndependentBucketOracle {
            fn new(initial: PlanCfg) -> Self {
                Self {
                    active: initial,
                    staged: None,
                    lkg: None,
                    max_observed_ts: 0,
                    last_epoch: 1,
                    last_gen: GenerationId(1),
                    expected_req_buckets: BTreeMap::new(),
                    expected_toggled_buckets: BTreeMap::new(),
                    expected_dist_buckets: BTreeMap::new(),
                    expected_gauge_buckets: BTreeMap::new(),
                    expected_set_buckets: BTreeMap::new(),
                }
            }

            fn effective_ts(&mut self, raw_ts: u64) -> u64 {
                let eff = raw_ts.max(self.max_observed_ts);
                self.max_observed_ts = eff;
                if let Some((cut_ts, next_cfg)) = self.staged {
                    if eff >= cut_ts {
                        self.lkg = Some(self.active);
                        self.active = next_cfg;
                        self.staged = None;
                    }
                }
                eff
            }

            fn bucket_key(&self, eff_ts: u64) -> (u64, u64) {
                let w = self.active.window;
                ((eff_ts / w) * w, w)
            }

            /// Independently predicts the exact transition kind and cut timestamp, asserting `outcome` matches.
            fn verify_and_apply_install(
                &mut self, next: PlanCfg, now_secs: u64, outcome: &InstallOutcome,
            ) -> Result<(), TestCaseError> {
                let requires_cut = next.window != self.active.window;
                if !requires_cut {
                    prop_assert!(
                        matches!(
                            outcome,
                            InstallOutcome::SwitchedImmediately {
                                reused_stateful_nodes: 1,
                                ..
                            }
                        ),
                        "oracle predicted SwitchedImmediately, got {outcome:?}"
                    );
                    self.staged = None;
                    self.lkg = Some(self.active);
                    self.active = next;
                } else {
                    let expected_cut = compute_shared_cut_boundary(
                        &[self.active.window, next.window],
                        now_secs.max(self.max_observed_ts),
                    )
                    .unwrap();
                    match outcome {
                        InstallOutcome::ScheduledCut { cut_timestamp_secs, .. } => {
                            prop_assert_eq!(
                                *cut_timestamp_secs,
                                expected_cut,
                                "oracle predicted cut at {}, got {}",
                                expected_cut,
                                cut_timestamp_secs
                            );
                        }
                        other => {
                            prop_assert!(false, "oracle predicted ScheduledCut at {expected_cut}, got {other:?}");
                        }
                    }
                    // Staging a cut does NOT clobber `lkg` until activation.
                    self.staged = Some((expected_cut, next));
                }
                Ok(())
            }

            fn assert_step_invariants(&mut self, mgr: &GenerationManager) -> Result<(), TestCaseError> {
                prop_assert!(mgr.epoch() >= self.last_epoch, "epoch must never decrease");
                prop_assert!(
                    mgr.active_generation() >= self.last_gen,
                    "active generation ID must never decrease"
                );
                self.last_epoch = mgr.epoch();
                self.last_gen = mgr.active_generation();

                match (self.staged, mgr.pending_cut_timestamp()) {
                    (Some((expected_cut, next_cfg)), Some(actual_cut)) => {
                        prop_assert_eq!(actual_cut, expected_cut);
                        prop_assert!(
                            actual_cut > self.max_observed_ts,
                            "P4 violated: cut_ts={actual_cut} <= max_observed_ts={}",
                            self.max_observed_ts
                        );
                        prop_assert_eq!(
                            actual_cut % self.active.window,
                            0,
                            "P1 violated: cut not aligned to old window"
                        );
                        prop_assert_eq!(
                            actual_cut % next_cfg.window,
                            0,
                            "P1 violated: cut not aligned to new window"
                        );
                    }
                    (None, None) => {}
                    (expected, actual) => {
                        prop_assert!(false, "pending cut mismatch: oracle={expected:?}, mgr={actual:?}");
                    }
                }
                Ok(())
            }
        }

        fn collect_nonzero_rate_buckets(metrics: &[Metric], name: &str) -> BTreeMap<(u64, u64), f64> {
            let mut out = BTreeMap::new();
            for m in metrics.iter().filter(|m| m.context().name() == name) {
                if let MetricValues::Rate(points, duration) = m.values() {
                    let w = duration.as_secs();
                    for (ts_opt, val) in points {
                        if let Some(ts) = ts_opt {
                            if val != 0.0 {
                                *out.entry((ts.get(), w)).or_insert(0.0) += val;
                            }
                        }
                    }
                }
            }
            out
        }

        fn collect_dist_buckets(metrics: &[Metric], name: &str) -> BTreeMap<(u64, u64), (u64, f64)> {
            let mut out = BTreeMap::new();
            for m in metrics.iter().filter(|m| m.context().name() == name) {
                if let MetricValues::Distribution(points) = m.values() {
                    for (ts_opt, sketch) in points {
                        if let Some(ts) = ts_opt {
                            let entry = out.entry((ts.get(), 0)).or_insert((0u64, 0.0f64));
                            entry.0 += sketch.count();
                            entry.1 += sketch.sum().unwrap_or(0.0);
                        }
                    }
                }
            }
            out
        }

        fn collect_gauge_buckets(metrics: &[Metric], name: &str) -> BTreeMap<u64, f64> {
            let mut out = BTreeMap::new();
            for m in metrics.iter().filter(|m| m.context().name() == name) {
                if let MetricValues::Gauge(points) = m.values() {
                    for (ts_opt, val) in points {
                        if let Some(ts) = ts_opt {
                            out.insert(ts.get(), val);
                        }
                    }
                }
            }
            out
        }

        fn collect_set_buckets(metrics: &[Metric], name: &str) -> BTreeMap<u64, f64> {
            let mut out = BTreeMap::new();
            for m in metrics.iter().filter(|m| m.context().name() == name) {
                if let MetricValues::Set(points) = m.values() {
                    for (ts_opt, cardinality) in points {
                        if let Some(ts) = ts_opt {
                            out.insert(ts.get(), cardinality);
                        }
                    }
                }
            }
            out
        }

        /// Verifies P1: emitted rate buckets for `metric_name` have strictly non-overlapping `[ts, ts + interval)`
        /// intervals across all window cuts.
        fn assert_rate_buckets_non_overlapping(metrics: &[Metric], metric_name: &str) -> Result<(), TestCaseError> {
            let mut intervals: Vec<(u64, u64)> = Vec::new();
            for m in metrics.iter().filter(|m| m.context().name() == metric_name) {
                if let MetricValues::Rate(points, duration) = m.values() {
                    let w = duration.as_secs();
                    prop_assert!(w > 0, "rate interval must be positive");
                    for (ts_opt, _) in points {
                        if let Some(ts) = ts_opt {
                            let start = ts.get();
                            intervals.push((start, start + w));
                        }
                    }
                }
            }
            intervals.sort_unstable();
            for pair in intervals.windows(2) {
                let (s1, e1) = pair[0];
                let (s2, _e2) = pair[1];
                prop_assert!(
                    e1 <= s2,
                    "P1 violated: overlapping emitted buckets [{s1}, {e1}) and [{s2}, {}) for `{metric_name}`",
                    pair[1].1
                );
            }
            Ok(())
        }

        fn make_chained_plan(w1: u64, w2: u64) -> ValidatedPlan {
            let plan = MetricPlan::builder()
                .node(
                    "in",
                    Op::Source {
                        stream: STREAM_DOGSTATSD.to_string(),
                    },
                )
                .node(
                    "agg1",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(w1).unwrap(),
                        context_limit: 100,
                        counter_expiry_secs: 0,
                        flush_open_windows: true,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node(
                    "agg2",
                    Op::Aggregate {
                        window_duration_secs: NonZeroU64::new(w2).unwrap(),
                        context_limit: 100,
                        counter_expiry_secs: 0,
                        flush_open_windows: true,
                        histogram: HistogramConfiguration::default(),
                    },
                )
                .node(
                    "out",
                    Op::Emit {
                        target: TARGET_PRIMARY.to_string(),
                    },
                )
                .edge("in", "agg1")
                .edge("agg1", "agg2")
                .edge("agg2", "out")
                .build();
            validate_plan(&plan).unwrap()
        }

        #[derive(Clone, Debug)]
        enum ChainedAction {
            Ingest {
                dt: u64,
                value: u16,
                clock_skew_back: u64,
            },
            Flush {
                dt: u64,
                clock_skew_back: u64,
            },
            CutWindows {
                dt: u64,
                w1: u64,
                w2: u64,
                clock_skew_back: u64,
            },
        }

        fn chained_action_strategy() -> impl Strategy<Value = ChainedAction> {
            prop_oneof![
                4 => (0u64..8, 1u16..50, skew_strategy()).prop_map(|(dt, value, clock_skew_back)| ChainedAction::Ingest { dt, value, clock_skew_back }),
                2 => (1u64..20, skew_strategy()).prop_map(|(dt, clock_skew_back)| ChainedAction::Flush { dt, clock_skew_back }),
                2 => (
                    0u64..5,
                    prop_oneof![
                        (Just(5u64), Just(15u64)),
                        (Just(5u64), Just(30u64)),
                        (Just(10u64), Just(30u64)),
                        (Just(10u64), Just(60u64)),
                        (Just(15u64), Just(60u64)),
                    ],
                    skew_strategy()
                )
                    .prop_map(|(dt, (w1, w2), clock_skew_back)| ChainedAction::CutWindows { dt, w1, w2, clock_skew_back }),
            ]
        }

        fn run_dst_actions(
            mgr: &mut GenerationManager, oracle: &mut IndependentBucketOracle, counter_expiry: u64,
            actions: Vec<DstAction>, now: &mut u64, emitted: &mut Vec<Metric>,
        ) -> Result<(), TestCaseError> {
            for action in actions {
                match action {
                    DstAction::IngestCounter {
                        dt,
                        value,
                        clock_skew_back,
                    } => {
                        *now += dt;
                        let raw_ts = now.saturating_sub(clock_skew_back);
                        let eff_ts = oracle.effective_ts(raw_ts);
                        let key = oracle.bucket_key(eff_ts);
                        let v = f64::from(value);
                        *oracle.expected_req_buckets.entry(key).or_insert(0.0) += v;
                        mgr.ingest(STREAM_DOGSTATSD, raw_ts, vec![Metric::counter("req", v)], |t, m| {
                            if t == TARGET_PRIMARY {
                                emitted.push(m);
                            }
                        })
                        .unwrap();
                    }
                    DstAction::IngestToggledCounter {
                        dt,
                        value,
                        clock_skew_back,
                    } => {
                        *now += dt;
                        let raw_ts = now.saturating_sub(clock_skew_back);
                        let eff_ts = oracle.effective_ts(raw_ts);
                        let key = oracle.bucket_key(eff_ts);
                        let v = f64::from(value);
                        if !oracle.active.block_toggled {
                            *oracle.expected_toggled_buckets.entry(key).or_insert(0.0) += v;
                        }
                        mgr.ingest(STREAM_DOGSTATSD, raw_ts, vec![Metric::counter("toggled", v)], |t, m| {
                            if t == TARGET_PRIMARY {
                                emitted.push(m);
                            }
                        })
                        .unwrap();
                    }
                    DstAction::IngestDistribution {
                        dt,
                        value,
                        clock_skew_back,
                    } => {
                        *now += dt;
                        let raw_ts = now.saturating_sub(clock_skew_back);
                        let eff_ts = oracle.effective_ts(raw_ts);
                        let key = oracle.bucket_key(eff_ts);
                        let v = f64::from(value);
                        let entry = oracle.expected_dist_buckets.entry(key).or_insert((0, 0.0));
                        entry.0 += 1;
                        entry.1 += v;
                        mgr.ingest(
                            STREAM_DOGSTATSD,
                            raw_ts,
                            vec![Metric::distribution("lat", v)],
                            |t, m| {
                                if t == TARGET_PRIMARY {
                                    emitted.push(m);
                                }
                            },
                        )
                        .unwrap();
                    }
                    DstAction::IngestGauge {
                        dt,
                        value,
                        clock_skew_back,
                    } => {
                        *now += dt;
                        let raw_ts = now.saturating_sub(clock_skew_back);
                        let eff_ts = oracle.effective_ts(raw_ts);
                        let key = oracle.bucket_key(eff_ts);
                        let v = f64::from(value);
                        oracle.expected_gauge_buckets.insert(key, v);
                        mgr.ingest(STREAM_DOGSTATSD, raw_ts, vec![Metric::gauge("temp", v)], |t, m| {
                            if t == TARGET_PRIMARY {
                                emitted.push(m);
                            }
                        })
                        .unwrap();
                    }
                    DstAction::IngestSet {
                        dt,
                        member_id,
                        clock_skew_back,
                    } => {
                        *now += dt;
                        let raw_ts = now.saturating_sub(clock_skew_back);
                        let eff_ts = oracle.effective_ts(raw_ts);
                        let key = oracle.bucket_key(eff_ts);
                        oracle.expected_set_buckets.entry(key).or_default().insert(member_id);
                        let member = format!("u{member_id}");
                        mgr.ingest(STREAM_DOGSTATSD, raw_ts, vec![Metric::set("users", member)], |t, m| {
                            if t == TARGET_PRIMARY {
                                emitted.push(m);
                            }
                        })
                        .unwrap();
                    }
                    DstAction::Flush { dt, clock_skew_back } => {
                        *now += dt;
                        let raw_ts = now.saturating_sub(clock_skew_back);
                        oracle.effective_ts(raw_ts);
                        mgr.flush(raw_ts, false, |t, m| {
                            if t == TARGET_PRIMARY {
                                emitted.push(m);
                            }
                        });
                    }
                    DstAction::StatelessReload { dt, block_toggled } => {
                        *now += dt;
                        let next_cfg = PlanCfg {
                            window: oracle.active.window,
                            block_toggled,
                        };
                        let blocked: &[&str] = if next_cfg.block_toggled { &["toggled"] } else { &[] };
                        let outcome = mgr
                            .install(
                                plan_with_window_expiry_and_filter(next_cfg.window, counter_expiry, blocked),
                                *now,
                            )
                            .unwrap();
                        oracle.verify_and_apply_install(next_cfg, *now, &outcome)?;
                    }
                    DstAction::WindowCut {
                        dt,
                        new_window,
                        clock_skew_back,
                    } => {
                        *now += dt;
                        let skewed_now = now.saturating_sub(clock_skew_back);
                        let next_cfg = PlanCfg {
                            window: new_window,
                            block_toggled: oracle.active.block_toggled,
                        };
                        let blocked: &[&str] = if next_cfg.block_toggled { &["toggled"] } else { &[] };
                        let outcome = mgr
                            .install(
                                plan_with_window_expiry_and_filter(next_cfg.window, counter_expiry, blocked),
                                skewed_now,
                            )
                            .unwrap();
                        oracle.verify_and_apply_install(next_cfg, skewed_now, &outcome)?;
                    }
                    DstAction::Rollback { dt } => {
                        *now += dt;
                        if let Some(lkg_cfg) = oracle.lkg {
                            let outcome = mgr.rollback(*now).unwrap();
                            oracle.verify_and_apply_install(lkg_cfg, *now, &outcome)?;
                        }
                    }
                }

                oracle.assert_step_invariants(mgr)?;
            }
            Ok(())
        }

        fn assert_oracle_matches_emitted(
            emitted: &[Metric], oracle: &IndependentBucketOracle,
        ) -> Result<(), TestCaseError> {
            // P1: non-overlapping intervals across ALL rate series (including synthetic zero-fill buckets).
            assert_rate_buckets_non_overlapping(emitted, "req")?;
            assert_rate_buckets_non_overlapping(emitted, "toggled")?;

            // P1 + P2 + P3: exact per-`(bucket_start, window_width)` equality for every non-zero counter bucket.
            prop_assert_eq!(
                collect_nonzero_rate_buckets(emitted, "req"),
                oracle.expected_req_buckets.clone()
            );
            prop_assert_eq!(
                collect_nonzero_rate_buckets(emitted, "toggled"),
                oracle.expected_toggled_buckets.clone()
            );

            // P2: exact per-bucket distribution count and sum.
            let actual_dist = collect_dist_buckets(emitted, "lat");
            let expected_dist: BTreeMap<(u64, u64), (u64, f64)> = oracle
                .expected_dist_buckets
                .iter()
                .map(|(&(ts, _), &stats)| ((ts, 0), stats))
                .collect();
            prop_assert_eq!(actual_dist.len(), expected_dist.len());
            for (k, (exp_c, exp_s)) in expected_dist {
                let (act_c, act_s) = actual_dist.get(&k).copied().unwrap_or((0, 0.0));
                prop_assert_eq!(act_c, exp_c, "distribution count mismatch at bucket {:?}", k);
                prop_assert!(
                    (act_s - exp_s).abs() < 1e-6,
                    "distribution sum mismatch at bucket {k:?}"
                );
            }

            // P2: exact per-bucket gauge last-write-wins.
            let actual_gauges = collect_gauge_buckets(emitted, "temp");
            let expected_gauges: BTreeMap<u64, f64> = oracle
                .expected_gauge_buckets
                .iter()
                .map(|(&(ts, _), &val)| (ts, val))
                .collect();
            prop_assert_eq!(actual_gauges, expected_gauges);

            // P2: exact per-bucket set cardinality.
            let actual_sets = collect_set_buckets(emitted, "users");
            let expected_sets: BTreeMap<u64, f64> = oracle
                .expected_set_buckets
                .iter()
                .map(|(&(ts, _), members)| (ts, members.len() as f64))
                .collect();
            prop_assert_eq!(actual_sets, expected_sets);

            Ok(())
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(128))]

            /// DST (P1, P2, P3, P4, P6): verifies exact per-bucket membership and multi-type conservation (counters,
            /// distributions, gauges, sets, dynamically filtered counters), non-overlapping emitted bucket intervals,
            /// backward clock-skew safety on ingest/flush/install, and independent transition predictions.
            #[test]
            fn property_test_dst_multi_type_conservation_and_bucket_non_overlap(
                initial_window in prop_oneof![Just(5u64), Just(10u64), Just(15u64)],
                counter_expiry in prop_oneof![Just(0u64), Just(20u64), Just(40u64)],
                actions in prop::collection::vec(dst_action_strategy(), 1..50),
            ) {
                let initial_cfg = PlanCfg {
                    window: initial_window,
                    block_toggled: false,
                };
                let mut mgr = GenerationManager::new(
                    plan_with_window_expiry_and_filter(initial_cfg.window, counter_expiry, &[]),
                    RuntimeBindings::default(),
                )
                .unwrap();
                let mut oracle = IndependentBucketOracle::new(initial_cfg);

                let mut now = 1_700_000_000u64;
                let mut emitted: Vec<Metric> = Vec::new();
                run_dst_actions(&mut mgr, &mut oracle, counter_expiry, actions, &mut now, &mut emitted)?;

                // Advance past any pending cut and drain on shutdown.
                if let Some(cut_ts) = mgr.pending_cut_timestamp() {
                    now = now.max(cut_ts + 1);
                }
                mgr.flush(now + 60, true, |t, m| {
                    if t == TARGET_PRIMARY {
                        emitted.push(m);
                    }
                });

                assert_oracle_matches_emitted(&emitted, &oracle)?;
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            /// DST (P5): verifies chained 2-aggregate DAGs (`agg1 -> agg2`) conserve 100% of counter values across
            /// arbitrary upstream and downstream window cuts and backward clock skew.
            #[test]
            fn property_test_dst_chained_two_aggregate_cuts_conserve_exact_totals(
                actions in prop::collection::vec(chained_action_strategy(), 1..40),
            ) {
                let mut mgr = GenerationManager::new(make_chained_plan(10, 30), RuntimeBindings::default()).unwrap();
                let mut now = 1_700_000_000u64;
                let mut expected_total = 0.0f64;
                let mut emitted = Vec::new();

                for action in actions {
                    match action {
                        ChainedAction::Ingest {
                            dt,
                            value,
                            clock_skew_back,
                        } => {
                            now += dt;
                            let v = f64::from(value);
                            expected_total += v;
                            mgr.ingest(
                                STREAM_DOGSTATSD,
                                now.saturating_sub(clock_skew_back),
                                vec![Metric::counter("req", v)],
                                |_, m| emitted.push(m),
                            )
                            .unwrap();
                        }
                        ChainedAction::Flush { dt, clock_skew_back } => {
                            now += dt;
                            mgr.flush(now.saturating_sub(clock_skew_back), false, |_, m| emitted.push(m));
                        }
                        ChainedAction::CutWindows {
                            dt,
                            w1,
                            w2,
                            clock_skew_back,
                        } => {
                            now += dt;
                            let outcome = mgr
                                .install(make_chained_plan(w1, w2), now.saturating_sub(clock_skew_back))
                                .unwrap();
                            if let InstallOutcome::ScheduledCut { cut_timestamp_secs, .. } = outcome {
                                prop_assert_eq!(cut_timestamp_secs % w1, 0);
                                prop_assert_eq!(cut_timestamp_secs % w2, 0);
                            }
                        }
                    }
                }

                if let Some(cut_ts) = mgr.pending_cut_timestamp() {
                    now = now.max(cut_ts + 1);
                }
                mgr.flush(now + 120, true, |_, m| emitted.push(m));

                prop_assert_eq!(sum_rate_counts(&emitted, "req"), expected_total);
                assert_rate_buckets_non_overlapping(&emitted, "req")?;
            }

            /// DST (P6): verifies immediate shutdown (`shutdown = true`) at any arbitrary point—including while a
            /// stateful cut is still pending—conserves 100% of admitted samples across all metric types and never
            /// activates an unreached generation.
            #[test]
            fn property_test_dst_shutdown_at_arbitrary_point_conserves_all_samples(
                initial_window in prop_oneof![Just(5u64), Just(10u64), Just(15u64)],
                actions in prop::collection::vec(dst_action_strategy(), 1..30),
            ) {
                let initial_cfg = PlanCfg {
                    window: initial_window,
                    block_toggled: false,
                };
                let mut mgr = GenerationManager::new(
                    plan_with_window_expiry_and_filter(initial_cfg.window, 0, &[]),
                    RuntimeBindings::default(),
                )
                .unwrap();
                let mut oracle = IndependentBucketOracle::new(initial_cfg);
                let mut now = 1_700_000_000u64;
                let mut emitted = Vec::new();

                run_dst_actions(&mut mgr, &mut oracle, 0, actions, &mut now, &mut emitted)?;

                // Shut down immediately at `now` without advancing past any pending cut.
                let gen_before_shutdown = mgr.active_generation();
                let cut_pending_in_future = mgr.pending_cut_timestamp().is_some_and(|cut_ts| now < cut_ts);
                mgr.flush(now, true, |t, m| {
                    if t == TARGET_PRIMARY {
                        emitted.push(m);
                    }
                });

                if cut_pending_in_future {
                    prop_assert_eq!(
                        mgr.active_generation(),
                        gen_before_shutdown,
                        "P6 violated: shutdown before cut must not activate unreached generation"
                    );
                }
                prop_assert_eq!(mgr.pending_cut_timestamp(), None);
                assert_oracle_matches_emitted(&emitted, &oracle)?;
            }
        }
    }
}
