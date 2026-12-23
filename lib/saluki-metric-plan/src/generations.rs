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
    engine::{EngineFlushCursor, FusedMetricEngine},
    interpreter::RuntimeBindings,
    ir::{NodeId, Op},
    telemetry::{OperatorTelemetry, RegionTelemetryDelta},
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

fn walk_reachable<'a>(
    adjacency: &BTreeMap<&'a NodeId, Vec<&'a NodeId>>, start: &'a NodeId, mut visit: impl FnMut(&'a NodeId),
) {
    let mut seen: BTreeSet<&'a NodeId> = BTreeSet::new();
    let mut stack: Vec<&'a NodeId> = adjacency.get(start).cloned().unwrap_or_default();
    while let Some(node_id) = stack.pop() {
        if !seen.insert(node_id) {
            continue;
        }
        visit(node_id);
        if let Some(next) = adjacency.get(node_id) {
            stack.extend(next.iter().copied());
        }
    }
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
    walk_reachable(&incoming, target_id, |node_id| {
        if let Some(op) = nodes.get(node_id) {
            if let Op::Source { stream } = op {
                sig.upstream_sources.insert(stream.clone());
            } else if operator_spec(op).stateful {
                sig.upstream_stateful.insert(node_id.clone());
            }
        }
    });
    walk_reachable(&outgoing, target_id, |node_id| {
        if let Some(op) = nodes.get(node_id) {
            if let Op::Emit { target } = op {
                sig.downstream_targets.insert(target.clone());
            } else if operator_spec(op).stateful {
                sig.downstream_stateful.insert(node_id.clone());
            }
        }
    });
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
    pending_telemetry: RegionTelemetryDelta,
    gauges_dirty: bool,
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
            pending_telemetry: RegionTelemetryDelta::default(),
            gauges_dirty: false,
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

    /// Drains accumulated per-operator telemetry and live-reload update counts since the last drain.
    ///
    /// When `include_gauges` is `true`, rule counts (including `0` for pruned no-op filter nodes) and active-context
    /// snapshots are included so RAR/status gauges initialize and reset cleanly.
    pub fn take_telemetry(&mut self, include_gauges: bool) -> RegionTelemetryDelta {
        let include_gauges = include_gauges || std::mem::take(&mut self.gauges_dirty);
        let mut delta = std::mem::take(&mut self.pending_telemetry);
        let mut active_ops = self.active.engine.take_telemetry(include_gauges);
        if include_gauges {
            let present: BTreeSet<NodeId> = active_ops.iter().map(|(id, _)| id.clone()).collect();
            for node in &self.active.plan.plan().nodes {
                if present.contains(&node.id) {
                    continue;
                }
                match &node.op {
                    Op::PrefixFilter { .. } => {
                        active_ops.push((
                            node.id.clone(),
                            OperatorTelemetry::PrefixFilter {
                                dropped_points: 0,
                                rule_count: 0,
                            },
                        ));
                    }
                    Op::TagFilter { .. } => {
                        active_ops.push((
                            node.id.clone(),
                            OperatorTelemetry::TagFilter {
                                tags_filtered: 0,
                                cache_hits: 0,
                                cache_misses: 0,
                                cache_evictions: 0,
                                rule_count: 0,
                            },
                        ));
                    }
                    _ => {}
                }
            }
        }
        delta.operators.extend(active_ops);
        delta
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

            record_filter_reconfig_updates(&self.active.plan, &new_plan, &mut self.pending_telemetry);
            self.pending_telemetry
                .operators
                .extend(self.active.engine.take_telemetry(false));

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

        self.max_observed_ts = effective_ts;
        self.active.engine.ingest_named(stream_idx, effective_ts, metrics, emit);

        Ok(AdmissionStamp {
            timestamp_secs: effective_ts,
            epoch: self.epoch,
            generation: self.active.id,
        })
    }

    /// Admits and processes a mixed batch where `classify` maps each metric to a logical `&'static str` stream name,
    /// falling back to `fallback_stream` when the active (post-cut) generation does not declare the classified stream.
    ///
    /// Streams directly into the engine without intermediate per-stream `Vec` buffering, caching the last
    /// `(&'static str ptr, stream_idx)` pair so homogeneous buffers resolve in one pointer comparison.
    pub fn ingest_classified_with_fallback(
        &mut self, fallback_stream: &str, timestamp_secs: u64, metrics: impl IntoIterator<Item = Metric>,
        mut classify: impl FnMut(&Metric) -> &'static str, mut emit: impl FnMut(&str, Metric),
    ) -> Result<AdmissionStamp, GenericError> {
        let effective_ts = timestamp_secs.max(self.max_observed_ts);
        if let Some(cut_ts) = self.pending_cut_timestamp() {
            if effective_ts >= cut_ts {
                self.complete_cut(cut_ts, &mut emit);
            }
        }

        let fallback_idx = self
            .active
            .engine
            .stream_index(fallback_stream)
            .ok_or_else(|| generic_error!("active generation does not declare stream `{fallback_stream}`"))?;

        let stream_entries: Vec<(String, usize)> = self
            .active
            .plan
            .plan()
            .nodes
            .iter()
            .filter_map(|node| match &node.op {
                Op::Source { stream } => self.active.engine.stream_index(stream).map(|idx| (stream.clone(), idx)),
                _ => None,
            })
            .collect();

        let mut last_name: Option<(&'static str, usize)> = None;
        self.max_observed_ts = effective_ts;
        self.active.engine.ingest_classified_named(
            effective_ts,
            metrics,
            |metric| {
                let stream_name = classify(metric);
                if let Some((prev_name, prev_idx)) = last_name {
                    if std::ptr::eq(prev_name.as_ptr(), stream_name.as_ptr()) && prev_name.len() == stream_name.len() {
                        return prev_idx;
                    }
                }
                let idx = stream_entries
                    .iter()
                    .find_map(|(name, idx)| (name == stream_name).then_some(*idx))
                    .unwrap_or(fallback_idx);
                last_name = Some((stream_name, idx));
                idx
            },
            emit,
        );

        Ok(AdmissionStamp {
            timestamp_secs: effective_ts,
            epoch: self.epoch,
            generation: self.active.id,
        })
    }

    /// Begins a bounded, chunked flush pass at `current_time_secs` (completing any reached stateful cut first).
    pub fn begin_flush(
        &mut self, current_time_secs: u64, shutdown: bool, mut emit: impl FnMut(&str, Metric),
    ) -> EngineFlushCursor {
        let effective_ts = current_time_secs.max(self.max_observed_ts);
        if let Some(cut_ts) = self.pending_cut_timestamp() {
            if effective_ts >= cut_ts {
                self.complete_cut(cut_ts, &mut emit);
            } else if shutdown {
                self.pending_cut = None;
            }
        }

        self.max_observed_ts = effective_ts;
        self.active.engine.begin_flush(effective_ts, shutdown)
    }

    /// Advances an in-progress chunked flush pass by up to `max_rows` retained contexts.
    ///
    /// Returns `true` while more flush work remains.
    pub fn flush_chunk(
        &mut self, cursor: &mut EngineFlushCursor, max_rows: usize, emit: impl FnMut(&str, Metric),
    ) -> bool {
        self.active.engine.flush_chunk_named(cursor, max_rows, emit)
    }

    /// Cancels an in-progress chunked flush pass cleanly.
    pub fn abort_flush(&mut self, cursor: EngineFlushCursor) {
        self.active.engine.abort_flush(cursor);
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
        self.active.engine.flush_named(effective_ts, shutdown, emit);
    }

    fn complete_cut(&mut self, cut_timestamp_secs: u64, emit: &mut impl FnMut(&str, Metric)) {
        let Some(mut pending) = self.pending_cut.take() else {
            return;
        };

        // Drain ALL remaining points (including any forward-skewed pre-stamped points >= `cut_timestamp_secs`) from
        // the retiring generation FIRST, so upstream aggregates flush through any unchanged downstream aggregates
        // before state is transferred and zero buffered points are dropped on retirement.
        if self.active.engine.has_buffered_state() {
            self.active.engine.drain_all_named(cut_timestamp_secs, emit);
        }

        record_filter_reconfig_updates(&self.active.plan, &pending.next.plan, &mut self.pending_telemetry);
        self.pending_telemetry
            .operators
            .extend(self.active.engine.take_telemetry(false));

        // Transfer any remaining state (such as idle counter keep-alive entries) from unchanged stateful nodes.
        if !pending.unchanged_stateful.is_empty() {
            let transferred = self.active.engine.take_stateful_cores(&pending.unchanged_stateful);
            pending.next.engine.restore_stateful_cores(transferred);
        }

        let previous = std::mem::replace(&mut self.active, pending.next);
        self.last_known_good = Some(previous.plan);
        self.epoch = self.epoch.saturating_add(1);
        self.gauges_dirty = true;
    }
}

fn record_filter_reconfig_updates(old: &ValidatedPlan, new: &ValidatedPlan, delta: &mut RegionTelemetryDelta) {
    let old_ops: BTreeMap<&NodeId, &Op> = old.plan().nodes.iter().map(|n| (&n.id, &n.op)).collect();
    for node in &new.plan().nodes {
        let Some(prev) = old_ops.get(&node.id) else {
            continue;
        };
        if *prev == &node.op {
            continue;
        }
        match &node.op {
            Op::PrefixFilter { .. } => delta.filterlist_updates.push((node.id.clone(), 1)),
            Op::TagFilter { .. } => delta.tag_filterlist_updates.push((node.id.clone(), 1)),
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "generations_tests.rs"]
mod tests;
