//! Rare sampler for traces.
//!
//! Samples traces for span signature combinations (env, service, name, resource, error type, HTTP status)
//! that aren't caught by the priority sampler. This ensures that rare or low-traffic trace shapes
//! are still represented in the sampled data.
//!
//! The sampler works by:
//! 1. Iterating top-level and measured spans in the trace.
//! 2. Computing a per-span signature (hashed from service, name, resource, error, etc.).
//! 3. Keeping the trace if any span's signature hasn't been seen within the cooldown TTL.
//! 4. Using a token bucket to cap the overall rate of rare traces kept.
//!
//! Mirrors `datadog-agent/pkg/trace/sampler/rare_sampler.go`.

use std::time::{Duration, Instant};

use saluki_common::{collections::FastHashMap, rate::TokenBucket};
use saluki_core::data_model::event::trace::{AttributeValue, Span, Trace};
use stringtheory::MetaString;

use super::signature::{span_hash_for_rare, ServiceSignature, Signature};
use super::telemetry::SamplerCounters;
use crate::common::datadog::get_trace_env;

/// The burst size for the token bucket rate limiter. Matches the Go agent default.
const RARE_SAMPLER_BURST: usize = 50;

/// Minimum time between TTL updates for an already-seen span signature.
/// Avoids churning the map when the same signature is seen repeatedly within the TTL window.
const TTL_RENEWAL_PERIOD: Duration = Duration::from_secs(60);

/// Metric key set on the root span of a rare-sampled trace.
pub(super) const RARE_KEY: &str = "_dd.rare";

/// Metric key indicating a span is a top-level span (legacy, set by the agent).
pub(super) const KEY_TOP_LEVEL: &str = "_top_level";

/// Metric key indicating a span is a top-level span, set directly by tracers/SDKs.
///
/// Modern Datadog tracers set this key instead of (or in addition to) `_top_level`. The Go agent
/// normalizes it into `_top_level` via `UpdateTracerTopLevel` when `ClientComputedTopLevel` is
/// true, but ADP doesn't run that normalization pass, so we check both keys directly.
const KEY_TRACER_TOP_LEVEL: &str = "_dd.top_level";

/// Metric key indicating a span is explicitly marked for stats computation.
const KEY_MEASURED: &str = "_dd.measured";

/// Tracks the set of span signatures seen within a single (env, service) shard.
struct SeenSpans {
    /// Maps span hash to the expiry `Instant` for that signature.
    expires: FastHashMap<u32, Instant>,
    /// Whether the map has been shrunk due to cardinality overflow.
    shrunk: bool,
    /// Maximum number of entries before triggering a shrink.
    cardinality: usize,
    telemetry: SamplerCounters,
}

impl SeenSpans {
    fn new(cardinality: usize, telemetry: SamplerCounters) -> Self {
        Self {
            expires: FastHashMap::default(),
            shrunk: false,
            cardinality,
            telemetry,
        }
    }

    /// Compute the effective signature for a raw span hash, applying the shrink modulus if needed.
    fn sign(&self, span_hash: u32) -> u32 {
        if self.shrunk {
            span_hash % self.cardinality as u32
        } else {
            span_hash
        }
    }

    /// Record an expiry for a span signature.
    ///
    /// Skips the update if the stored entry is still live and the new expiry isn't meaningfully
    /// later (within `TTL_RENEWAL_PERIOD`). If the stored entry is already expired, always updates.
    /// This mirrors the Go agent's `ttlRenewalPeriod` check, which assumes `TTL > TTL_RENEWAL_PERIOD`.
    fn add(&mut self, now: Instant, expire: Instant, span_hash: u32) {
        let sig = self.sign(span_hash);
        if let Some(&stored) = self.expires.get(&sig) {
            // Only skip if the stored entry is still live and the new expiry isn't meaningfully later.
            if stored > now && expire.duration_since(stored) < TTL_RENEWAL_PERIOD {
                return;
            }
        }
        self.expires.insert(sig, expire);
        if self.expires.len() > self.cardinality {
            self.shrink();
        }
    }

    /// Returns the stored expiry for a span signature, if any.
    fn get_expire(&self, sig: u32) -> Option<&Instant> {
        self.expires.get(&sig)
    }

    /// Shrink the map to cap cardinality. Signatures are collapsed into `cardinality` buckets via
    /// modular hashing. Matches the Go agent's shrink behavior.
    fn shrink(&mut self) {
        self.telemetry.record_rare_shrink();
        let cardinality = self.cardinality;
        let old = std::mem::take(&mut self.expires);
        self.expires.reserve(cardinality);
        for (h, expire) in old {
            self.expires.insert(h % cardinality as u32, expire);
        }
        self.shrunk = true;
    }
}

/// Rare sampler: keeps traces whose span signatures haven't been seen within the cooldown TTL.
///
/// Traces that pass through the rare sampler have `_dd.rare = 1` set on the first matching span.
pub(super) struct RareSampler {
    enabled: bool,
    token_bucket: TokenBucket,
    ttl: Duration,
    cardinality: usize,
    /// Keyed by (env, service) shard signature.
    seen: FastHashMap<Signature, SeenSpans>,
    telemetry: SamplerCounters,
}

/// The result of running the rare sampler over a trace.
enum RareOutcome {
    /// A new or expired signature was kept by the limiter.
    Kept,
    /// A new or expired signature was denied by the limiter.
    Missed,
    /// No span carried a new or expired signature: steady-state traffic.
    NoCandidate,
}

impl RareSampler {
    pub(super) fn new(enabled: bool, tps: f64, ttl: Duration, cardinality: usize, telemetry: SamplerCounters) -> Self {
        Self {
            enabled,
            token_bucket: TokenBucket::new(tps, RARE_SAMPLER_BURST),
            ttl,
            cardinality,
            seen: FastHashMap::default(),
            telemetry,
        }
    }

    /// Turns rare sampling on or off without forgetting previously seen span signatures.
    ///
    /// The rate limiter also keeps its state, as in the Datadog Agent's `pkg/trace/sampler/rare_sampler.go`.
    pub(super) fn set_enabled(&mut self, enabled: bool) -> &mut Self {
        self.enabled = enabled;
        self
    }

    /// Sample a trace. Returns `true` if the trace should be kept by the rare sampler.
    ///
    /// Iterates top-level and measured spans. If any span has a signature that hasn't been seen
    /// within the TTL, the sampler attempts to consume a token and keep the trace. Only a genuine
    /// limiter denial counts as a miss: traces with no new or expired signature are steady-state
    /// traffic and move neither counter.
    pub(super) fn sample(&mut self, trace: &mut Trace, root_span_idx: usize) -> bool {
        if !self.enabled {
            return false;
        }
        match self.handle_trace(trace, root_span_idx) {
            RareOutcome::Kept => {
                self.telemetry.record_rare_hit();
                true
            }
            RareOutcome::Missed => {
                self.telemetry.record_rare_miss();
                false
            }
            RareOutcome::NoCandidate => false,
        }
    }

    fn handle_trace(&mut self, trace: &mut Trace, root_span_idx: usize) -> RareOutcome {
        let now = Instant::now();
        let env = get_trace_env(trace, root_span_idx).map(|e| e.as_ref()).unwrap_or("");

        let Some(sampled_idx) = self.find_rare_span(trace, env, now) else {
            return RareOutcome::NoCandidate;
        };

        if !self.token_bucket.allow() {
            return RareOutcome::Missed;
        }

        // Update the TTL values first (last use of env; NLL ends the borrow of trace here).
        self.record_all_top_level_spans(trace, env, now, now + self.ttl);

        // Now safe to mutably borrow trace.
        if let Some(span) = trace.spans_mut().get_mut(sampled_idx) {
            span.attributes
                .insert(MetaString::from_static(RARE_KEY), AttributeValue::Float(1.0));
        }

        RareOutcome::Kept
    }

    /// Find the index of the first top-level or measured span whose signature has expired or is new.
    fn find_rare_span(&mut self, trace: &Trace, env: &str, now: Instant) -> Option<usize> {
        let spans = trace.spans();
        for (i, span) in spans.iter().enumerate() {
            if !is_top_level_or_measured(span) {
                continue;
            }
            let shard_sig = ServiceSignature::new(span.service(), env).hash();
            let span_hash = span_hash_for_rare(span);
            let seen = self
                .seen
                .entry(shard_sig)
                .or_insert_with(|| SeenSpans::new(self.cardinality, self.telemetry.clone()));
            let sig = seen.sign(span_hash);
            let expired = seen.get_expire(sig).is_none_or(|expire| now > *expire);
            if expired {
                return Some(i);
            }
        }
        None
    }

    fn record_all_top_level_spans(&mut self, trace: &Trace, env: &str, now: Instant, expire: Instant) {
        for span in trace.spans() {
            if !is_top_level_or_measured(span) {
                continue;
            }
            let shard_sig = ServiceSignature::new(span.service(), env).hash();
            let span_hash = span_hash_for_rare(span);
            let seen = self
                .seen
                .entry(shard_sig)
                .or_insert_with(|| SeenSpans::new(self.cardinality, self.telemetry.clone()));
            seen.add(now, expire, span_hash);
        }
    }
}

/// Returns `true` if the span is top-level or measured.
///
/// Checks `_top_level` (agent-set), `_dd.top_level` (tracer-set), and `_dd.measured`, mirroring
/// `HasTopLevel` + `IsMeasured` in the Go agent's `traceutil` package.
fn is_top_level_or_measured(span: &Span) -> bool {
    span.attributes
        .get(KEY_TOP_LEVEL)
        .and_then(AttributeValue::as_f64)
        .is_some_and(|v| v == 1.0)
        || span
            .attributes
            .get(KEY_TRACER_TOP_LEVEL)
            .and_then(AttributeValue::as_f64)
            .is_some_and(|v| v == 1.0)
        || span
            .attributes
            .get(KEY_MEASURED)
            .and_then(AttributeValue::as_f64)
            .is_some_and(|v| v == 1.0)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use saluki_common::collections::FastHashMap;
    use saluki_core::data_model::event::trace::{
        AttributeValue, AttributeValueExt, Span as DdSpan, Trace, TraceIngestInfo,
    };
    use stringtheory::MetaString;

    use super::super::telemetry::SamplerCounters;
    use super::{
        span_hash_for_rare, RareSampler, ServiceSignature, KEY_MEASURED, KEY_TOP_LEVEL, KEY_TRACER_TOP_LEVEL, RARE_KEY,
    };

    fn make_span_with_metrics(
        service: &str, name: &str, resource: &str, metrics: FastHashMap<MetaString, f64>,
    ) -> DdSpan {
        let attrs: FastHashMap<MetaString, AttributeValue> = metrics
            .into_iter()
            .map(|(k, v)| (k, AttributeValue::Float(v)))
            .collect();
        DdSpan::new(
            MetaString::from(service),
            MetaString::from(name),
            MetaString::from(resource),
            MetaString::from("web"),
            1,
            0,
            0,
            1000,
            0,
        )
        .with_attributes(attrs)
    }

    fn make_top_level_span(service: &str, name: &str, resource: &str) -> DdSpan {
        let mut metrics = FastHashMap::default();
        metrics.insert(MetaString::from(KEY_TOP_LEVEL), 1.0);
        make_span_with_metrics(service, name, resource, metrics)
    }

    fn make_measured_span(service: &str, name: &str, resource: &str) -> DdSpan {
        let mut metrics = FastHashMap::default();
        metrics.insert(MetaString::from(KEY_MEASURED), 1.0);
        make_span_with_metrics(service, name, resource, metrics)
    }

    fn make_plain_span(service: &str, name: &str, resource: &str) -> DdSpan {
        make_span_with_metrics(service, name, resource, FastHashMap::default())
    }

    fn make_trace(spans: Vec<DdSpan>) -> Trace {
        Trace::new(spans, TraceIngestInfo::Datadog)
    }

    #[test]
    fn disabled_sampler_never_keeps() {
        let mut sampler = RareSampler::new(false, 5.0, Duration::from_secs(300), 200, SamplerCounters::new());
        let mut trace = make_trace(vec![make_top_level_span("svc", "op", "res")]);
        assert!(!sampler.sample(&mut trace, 0));
    }

    #[test]
    fn new_signature_is_kept() {
        let mut sampler = RareSampler::new(true, 5.0, Duration::from_secs(300), 200, SamplerCounters::new());
        let mut trace = make_trace(vec![make_top_level_span("svc", "op", "res")]);
        assert!(sampler.sample(&mut trace, 0));
        // The rare key should be set on the sampled span.
        assert_eq!(
            trace.spans()[0]
                .attributes
                .get(RARE_KEY)
                .and_then(AttributeValue::as_float),
            Some(1.0)
        );
    }

    #[test]
    fn same_signature_within_ttl_is_dropped() {
        let mut sampler = RareSampler::new(true, 5.0, Duration::from_secs(300), 200, SamplerCounters::new());
        let mut trace1 = make_trace(vec![make_top_level_span("svc", "op", "res")]);
        assert!(sampler.sample(&mut trace1, 0));

        // Same signature, within TTL: dropped, and steady-state traffic moves neither counter.
        let mut trace2 = make_trace(vec![make_top_level_span("svc", "op", "res")]);
        assert!(!sampler.sample(&mut trace2, 0));
        assert_eq!(sampler.telemetry.rare_totals(), (1, 0, 0));
    }

    #[test]
    fn traces_differing_only_in_numeric_status_code_are_both_kept() {
        let mut sampler = RareSampler::new(true, 5.0, Duration::from_secs(300), 200, SamplerCounters::new());
        let trace_with_code = |code: i64| {
            let mut span = make_top_level_span("svc", "op", "res");
            span.attributes
                .insert(MetaString::from("http.status_code"), AttributeValue::Int(code));
            make_trace(vec![span])
        };

        assert!(sampler.sample(&mut trace_with_code(200), 0));
        assert!(sampler.sample(&mut trace_with_code(404), 0));
        // Each code is now known, so a repeat of either code is dropped.
        assert!(!sampler.sample(&mut trace_with_code(200), 0));
        assert!(!sampler.sample(&mut trace_with_code(404), 0));
    }

    #[test]
    fn non_top_level_span_not_considered() {
        let mut sampler = RareSampler::new(true, 5.0, Duration::from_secs(300), 200, SamplerCounters::new());
        // Span is NOT top-level and NOT measured.
        let mut trace = make_trace(vec![make_plain_span("svc", "op", "res")]);
        assert!(!sampler.sample(&mut trace, 0));
    }

    #[test]
    fn measured_span_is_considered() {
        let mut sampler = RareSampler::new(true, 5.0, Duration::from_secs(300), 200, SamplerCounters::new());
        let mut trace = make_trace(vec![make_measured_span("svc", "op", "res")]);
        assert!(sampler.sample(&mut trace, 0));
    }

    #[test]
    fn different_signatures_are_independent() {
        let mut sampler = RareSampler::new(true, 5.0, Duration::from_secs(300), 200, SamplerCounters::new());

        // Keep trace with signature A.
        let mut trace_a = make_trace(vec![make_top_level_span("svc", "op", "resource-a")]);
        assert!(sampler.sample(&mut trace_a, 0));

        // Trace with signature B (different resource) should still be considered rare.
        let mut trace_b = make_trace(vec![make_top_level_span("svc", "op", "resource-b")]);
        assert!(sampler.sample(&mut trace_b, 0));

        // Trace with signature A again: should be dropped (within TTL).
        let mut trace_a2 = make_trace(vec![make_top_level_span("svc", "op", "resource-a")]);
        assert!(!sampler.sample(&mut trace_a2, 0));
    }

    #[test]
    fn rate_limit_drops_excess_rare_traces() {
        // Use a very low TPS so the bucket doesn't refill during the loop, then create 60 distinct
        // signatures to exceed the burst of 50. We're testing the burst cap, not the refill rate.
        let mut sampler = RareSampler::new(
            true,
            0.000_000_001,
            Duration::from_secs(300),
            200,
            SamplerCounters::new(),
        );

        let mut kept = 0usize;
        for i in 0..60usize {
            // Each trace has a unique resource so they're all distinct signatures.
            let mut trace = make_trace(vec![make_top_level_span("svc", "op", &format!("res-{}", i))]);
            if sampler.sample(&mut trace, 0) {
                kept += 1;
            }
        }

        // We have a burst of 50, so exactly 50 should be kept.
        assert_eq!(kept, 50);
    }

    #[test]
    fn ttl_expiration_allows_resampling() {
        // Use a very short TTL so we can observe expiry in a test.
        let mut sampler = RareSampler::new(true, 100.0, Duration::from_millis(10), 200, SamplerCounters::new());

        let mut trace1 = make_trace(vec![make_top_level_span("svc", "op", "res")]);
        assert!(sampler.sample(&mut trace1, 0));

        // Within TTL: dropped.
        let mut trace2 = make_trace(vec![make_top_level_span("svc", "op", "res")]);
        assert!(!sampler.sample(&mut trace2, 0));

        // Wait for TTL to expire, then the same signature should be rare again.
        std::thread::sleep(Duration::from_millis(20));
        let mut trace3 = make_trace(vec![make_top_level_span("svc", "op", "res")]);
        assert!(sampler.sample(&mut trace3, 0));
    }

    #[test]
    fn cardinality_limit_shrinks_shard() {
        // Fill a shard beyond its cardinality limit and verify the map stays bounded.
        let cardinality = 10usize;
        let mut sampler = RareSampler::new(
            true,
            1000.0,
            Duration::from_secs(300),
            cardinality,
            SamplerCounters::new(),
        );

        for i in 0..(cardinality + 5) {
            let mut trace = make_trace(vec![make_top_level_span("svc", "op", &format!("res-{}", i))]);
            let _ = sampler.sample(&mut trace, 0);
        }

        for seen in sampler.seen.values() {
            assert!(seen.expires.len() <= cardinality);
        }
    }

    /// Samples a trace of one top-level span of `service` with `resource`.
    fn sample(sampler: &mut RareSampler, service: &str, resource: &str) -> bool {
        sampler.sample(&mut make_trace(vec![make_top_level_span(service, "op", resource)]), 0)
    }

    /// Returns the bucket that a top-level span of `service` with `resource` falls in once a shard holds `cardinality`
    /// buckets.
    fn bucket_of(service: &str, resource: &str, cardinality: usize) -> u32 {
        span_hash_for_rare(&make_top_level_span(service, "op", resource)) % cardinality as u32
    }

    /// Returns `count` resources with the prefix `prefix` for which `wanted` accepts the bucket of `service`.
    fn resources_in_buckets(
        service: &str, prefix: &str, cardinality: usize, count: usize, wanted: impl Fn(u32) -> bool,
    ) -> Vec<String> {
        let resources: Vec<String> = (0..10_000)
            .map(|i| format!("{prefix}-{i}"))
            .filter(|resource| wanted(bucket_of(service, resource, cardinality)))
            .take(count)
            .collect();
        assert_eq!(resources.len(), count, "too few resources fall in a wanted bucket");
        resources
    }

    /// A shard that holds more signatures than its cardinality folds them into `cardinality` buckets, and from then on
    /// a span is kept only when its bucket is free. Another shard is not folded.
    ///
    /// This is `seenSpans.add`, `shrink` and `sign` in `pkg/trace/sampler/rare_sampler.go` of the Datadog Agent, which
    /// the sampler matches.
    #[test]
    fn full_shard_folds_signatures_into_buckets() {
        let cardinality = 8usize;
        let mut sampler = RareSampler::new(
            true,
            1000.0,
            Duration::from_secs(300),
            cardinality,
            SamplerCounters::new(),
        );
        let shard = ServiceSignature::new("svc-a", "").hash();
        let other_shard = ServiceSignature::new("svc-b", "").hash();

        // The signatures of the shard fall in two of the buckets, so that the others are free after the fold. Each new
        // signature is kept, and the shard holds one entry for each until it overflows.
        let live = [0, 1];
        let fill = resources_in_buckets("svc-a", "fill", cardinality, cardinality + 1, |bucket| {
            live.contains(&bucket)
        });
        for resource in &fill[..cardinality] {
            assert!(sample(&mut sampler, "svc-a", resource));
        }
        assert!(!sampler.seen[&shard].shrunk);
        assert_eq!(sampler.seen[&shard].expires.len(), cardinality);

        assert!(sample(&mut sampler, "svc-a", &fill[cardinality]));
        let folded = &sampler.seen[&shard];
        assert!(folded.shrunk);
        assert!(folded.expires.keys().all(|bucket| live.contains(bucket)));
        assert_eq!(folded.expires.len(), live.len());

        // A new signature in a live bucket is not rare, although the sampler never saw the signature.
        let colliding =
            resources_in_buckets("svc-a", "colliding", cardinality, 1, |bucket| live.contains(&bucket)).remove(0);
        assert!(!sample(&mut sampler, "svc-a", &colliding));

        // A new signature in a free bucket is kept, and takes the bucket.
        let free = resources_in_buckets("svc-a", "free", cardinality, 1, |bucket| !live.contains(&bucket)).remove(0);
        assert!(sample(&mut sampler, "svc-a", &free));
        assert!(!sample(&mut sampler, "svc-a", &free));
        assert_eq!(sampler.seen[&shard].expires.len(), live.len() + 1);

        // The other shard has not overflowed, so it keeps each signature as it is, and not as a bucket.
        assert!(sample(&mut sampler, "svc-b", &colliding));
        assert!(!sample(&mut sampler, "svc-b", &colliding));
        assert!(!sampler.seen[&other_shard].shrunk);
        assert_eq!(sampler.seen[&other_shard].expires.len(), 1);
    }

    #[test]
    fn span_eligibility() {
        // Mirrors TestConsideredSpans from the Go agent.
        // Use distinct service names so each case gets a fresh shard with no prior state.
        type Case = (&'static str, &'static [(&'static str, f64)], bool);
        let cases: &[Case] = &[
            ("top-level", &[(KEY_TOP_LEVEL, 1.0)], true),
            ("tracer-top-level", &[(KEY_TRACER_TOP_LEVEL, 1.0)], true),
            ("measured", &[(KEY_MEASURED, 1.0)], true),
            ("plain", &[], false),
        ];

        let mut sampler = RareSampler::new(true, 100.0, Duration::from_secs(300), 200, SamplerCounters::new());
        for &(service, metrics, expected) in cases {
            let mut m = FastHashMap::default();
            for &(k, v) in metrics {
                m.insert(MetaString::from(k), v);
            }
            let mut trace = make_trace(vec![make_span_with_metrics(service, "op", "res", m)]);
            assert_eq!(sampler.sample(&mut trace, 0), expected, "case: {service}");
        }
    }

    #[test]
    fn multiple_top_level_spans_rare_flag_on_first_new_signature() {
        // Mirrors TestMultipleTopeLevels from the Go agent exactly.
        // r1 and r2 are in the same service shard.
        //
        // Trace 1 [r1]:       r1 new → kept, r1 gets _dd.rare=1. r1 TTL set.
        // Trace 2 [r1, r2]:   r1 within TTL (skipped), r2 new → kept, r2 gets _dd.rare=1.
        //                     Sampling trace 2 refreshes the TTL of both r1 and r2.
        // Trace 3 [r1]:       the r1 TTL was refreshed by trace 2 → dropped.
        let mut sampler = RareSampler::new(true, 100.0, Duration::from_secs(300), 200, SamplerCounters::new());

        let mut trace1 = make_trace(vec![make_top_level_span("s1", "op", "r1")]);
        assert!(sampler.sample(&mut trace1, 0));
        assert_eq!(
            trace1.spans()[0]
                .attributes
                .get(RARE_KEY)
                .and_then(AttributeValue::as_float),
            Some(1.0)
        );

        let mut trace2 = make_trace(vec![
            make_top_level_span("s1", "op", "r1"),
            make_top_level_span("s1", "op", "r2"),
        ]);
        assert!(sampler.sample(&mut trace2, 0));
        assert_eq!(
            trace2.spans()[0]
                .attributes
                .get(RARE_KEY)
                .and_then(AttributeValue::as_float),
            None,
            "r1 should not get rare flag"
        );
        assert_eq!(
            trace2.spans()[1]
                .attributes
                .get(RARE_KEY)
                .and_then(AttributeValue::as_float),
            Some(1.0),
            "r2 should get rare flag"
        );

        let mut trace3 = make_trace(vec![make_top_level_span("s1", "op", "r1")]);
        assert!(!sampler.sample(&mut trace3, 0));
    }
}
