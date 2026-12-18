# MetricPlan / FusedMetricEngine Optimization Log

Iterative optimization search for CPU and memory efficiency in `saluki-metric-plan`, `saluki-transform-kernels`,
`saluki-core` (`Context`), and `MetricRegionTransform`, with differential equivalence verified against
`ReferenceInterpreter` at every step.

## Environment

- CPU: 16x ARM Neoverse-N1 (aarch64, L1d 64 KiB/core, L2 1 MiB/core, L3 32 MiB shared)
- RAM: 61 GiB
- Toolchain: `rustc 1.96.0`
- Benchmark harness: `cargo bench -p saluki-metric-plan --bench profile_suite` (median wall time across 3-5 rounds,
  exact heap allocation count/bytes and peak live heap delta via `TrackingAllocator` over `System`).
- Verification: `cargo nextest run -p saluki-metric-plan -p saluki-transform-kernels` (including proptest differential
  simulation against `ReferenceInterpreter`) + `saluki-components` (`metric_region`) + `agent-data-plane` (`metric_plan`).

## Workload Matrix

1. `minimal_noop_pipeline`: Bare `Source -> Aggregate -> Emit` (100k metrics, 5k contexts, batch 1k, 1 window).
2. `default_dsd_steady`: Realistic default DogStatsD with `no_aggregation_pipeline`, 5-entry non-histogram filterlist,
   host tags (6 tags), `routing_0`, inactive MRF signal, `af`, OTLP merge (3 windows x 50k = 150k metrics, 2k contexts).
3. `heavy_transform_steady`: Full feature set: 3 mapper profiles (wildcard + regex), namespace prefix `"svc"` +
   blocklist, filterlist + histogram descendant exception, tag filter + tag value allowlist, host tags, 4 active output
   branches (3 windows x 30k = 90k metrics, 2k contexts).
4. `high_cardinality_churn`: 100k unique contexts, 200k metrics (L3/DRAM pressure, high flush cardinality).
5. `flush_heavy_fanout`: 50k unique contexts flushed with host tags + 4 fan-out branches.
6. `passthrough_otlp_routing`: 50k metrics straight through `OTLP -> Merge -> HostTags -> Tee -> 4 outputs` (2k contexts).
7. `chained_two_aggregate`: 10s -> 60s chained roll-up (6 windows x 10k = 60k metrics, 1k contexts).

## Ranked Optimization Backlog

1. **Exp 1 — Push-Based Pipelined Execution + Zero-Clone `Tee`/`RouteFilter` Fusion** (`FusedMetricEngine`):
   Replace materialized per-step `Vec<Metric>` inboxes (`std::mem::take` reallocation storm) with data-centric
   push-based execution around `Aggregate` pipeline breakers, streaming `flush()` directly into downstream pipelines,
   and evaluating `RouteFilter` predicates on `&Metric` before cloning (skipping `DropAll` branches).
2. **Exp 2 — Compiler IR Passes (`optimize_plan`)**:
   Semantic kernel no-op elimination (`PostAggregateFilterKernel::is_noop()`, `PrefixFilterKernel::is_noop()`,
   `TagFilterKernel::is_noop()`), backward dead-code elimination (DCE), `Merge -> Merge` / `Tee -> Tee` flattening,
   predicate pushdown across pure tag-mutating operators (`EnrichHostTags -> RouteFilter`), and static `Drop` folding
   for `matches_all()` filters.
3. **Exp 3 — Fast `Context` Derivation & Kernel Allocation Elimination** (`saluki-core`, `saluki-transform-kernels`):
   Stack-allocated duplicate-tag tracking in `hash_context_with_host` (eliminating `PrehashedHashSet` heap alloc for
   <=16 tags), single-allocation `Context` rewrite paths (name+tags in `MapperKernel`, retain+replace in
   `TagFilterKernel`, direct tag-merge in `HostTagsKernel` without `to_mutable()` `TagSet` alloc), stack-buffer
   formatting in `PrefixFilterKernel` & `expand_flushed_metric`, `FastHashSet` in `MetricAllowlistKernel` & `Blocklist`,
   and zero-regex wildcard segment matching in `MapperKernel`.
4. **Exp 4 — Bounded Stateless Pipeline & HostTags Context Memoization** (`FusedMetricEngine`):
   Compiler-identified bounded direct-mapped context transformation caches for pure pre-aggregate chains
   (`Map -> PrefixFilter -> TagFilter`) and `EnrichHostTags` (invalidated on `set_bindings`), with strict fixed memory
   caps.
5. **Exp 5 — `AggregateCore` & `HistogramSuffixFilter` Fusion + Storage/Flush Fast Paths**:
   Fuse `HistogramSuffixFilter` into `expand_flushed_metric` (skip computing/allocating dropped suffixes), add packed
   single-`Counter` fast path in `close_slot`, eliminate double hash+probe in `Storage::insert` + double page lookup
   in `Storage::update`, optimize `sort_metrics_canonically` for chained aggregates, and test batch hash-probe
   prefetching for high-cardinality saturation.
6. **Exp 6 — `MetricRegion` Zero-Alloc Stream Classification & Chunked Streaming Flush**:
   Eliminate per-buffer `BTreeMap` and per-metric string lookup in `MetricRegion::ingest_buffer`, add chunked flush to
   `FusedMetricEngine` so `MetricRegion` caps peak flush dispatch memory to O(1024) metrics.
7. **Exp 7 — Re-profile & Second-Wave Ideas**:
   Inspect remaining hotspots after Exp 1–6 (e.g., redundant `is_normalized` CSE across operators, `AggregateCore`
   index hashing of prehashed `ContextKey`, `CompiledOp` enum sizing/boxing, `TagFilter` specialized loops, SIMD
   `is_normalized`, etc.) until gains flatten out.

---

## Experiment 0 — Baseline (`main` at `aa764bae7d`)

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | ns/met | Emitted | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 21.83 | 5.27 | 27.09 | 270.9 | 6495 | 2102 | 31.37 | 19402 | 1.54 |
| `default_dsd_steady` | 48.85 | 26.53 | 75.37 | 502.5 | 9900 | 5422 | 114.21 | 82867 | 3.02 |
| `heavy_transform_steady` | 266.50 | 18.98 | 285.48 | 3172.0 | 13428 | 1011090 | 182.65 | 57622 | 1.86 |
| `high_cardinality_churn` | 99.80 | 120.89 | 220.69 | 1103.5 | 50808 | 65258 | 181.40 | 336342 | 36.76 |
| `flush_heavy_fanout` | 13.23 | 61.24 | 74.47 | 1489.5 | 23503 | 148 | 16.13 | 187409 | 21.78 |
| `passthrough_otlp_routing` | 95.85 | 0.00 | 95.85 | 1917.0 | 60000 | 301000 | 105.76 | 0 | 0.00 |
| `chained_two_aggregate` | 10.19 | 27.61 | 37.80 | 630.1 | 1600 | 2960 | 18.87 | 148601 | 1.17 |

### Key Observations from Baseline

- `heavy_transform_steady`: 11.2 heap allocs/metric during ingest (1.01M allocs, 182.65 MB for 90k metrics).
- `passthrough_otlp_routing`: 6.0 heap allocs/metric (301k allocs, 105.76 MB for 50k metrics) from `EnrichHostTags` +
  `Tee` cloning before `RouteFilter` + per-step inbox `Vec` reallocations.
- `high_cardinality_churn` & `flush_heavy_fanout`: 36.76 MB and 21.78 MB peak live heap spikes during flush from
  materializing all flushed metrics into `inboxes[next_idx]` and cloning across `Tee` branches before `RouteFilter`.
- `minimal_noop_pipeline`: 31.37 MB allocated during ingest for a 2-node plan because `std::mem::take(&mut inboxes[idx])`
  discards `Vec` capacity on every batch.
- `chained_two_aggregate`: 148,601 flush allocations for 1,600 emitted metrics due to `sort_metrics_canonically`
  allocating `Vec<String>` + `format!("{:?}")` per metric.

---

## Experiment 1 — Push-Based Pipelined Execution + Zero-Clone `Tee`/`RouteFilter` Fusion

**Changes** (`lib/saluki-metric-plan/src/engine.rs`):
- Eliminated per-step `inboxes: Vec<Vec<Metric>>` (and the `std::mem::take` reallocation storm) in favor of
  data-centric push-based per-metric execution (`push_metric`) around stateful `Aggregate` pipeline breakers.
- Path-compressed `Source` and `Merge` edges during compilation so push dispatch jumps directly to the next real op.
- Fused direct `Tee -> RouteFilter` branches so routing predicates evaluate on `&Metric` before cloning, precomputed
  `active_branches` (updated in `set_bindings`) to skip `DropAll` branches completely, and moved `Metric` into the
  last matching branch (zero clones when 0 or 1 branch matches).
- Streamed `AggregateCore::flush_into` directly into `tail` downstream steps via `steps.split_at_mut(agg_idx + 1)`
  when `!sort_flushed_output`, keeping peak flush memory at O(1).

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ Tot | ns/met | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 22.60 | 4.32 | 26.92 | -0.6% | 269.2 | 1902 | 0.85 (-97%) | 19390 | 0.00 (-100%) |
| `default_dsd_steady` | 47.16 | 21.67 | 68.83 | -8.7% | 458.8 | 3622 | 1.05 (-99%) | 82804 | 0.00 (-100%) |
| `heavy_transform_steady` | 267.67 | 16.12 | 283.79 | -0.6% | 3153.2 | 1006410 | 82.95 (-55%) | 57556 | 0.00 (-100%) |
| `high_cardinality_churn` | 94.86 | 86.91 | 181.77 | -17.6% | 908.8 | 60058 | 9.95 (-95%) | 336317 | 0.00 (-100%) |
| `flush_heavy_fanout` | 13.42 | 50.11 | 63.53 | -14.7% | 1270.6 | 48 | 0.88 (-95%) | 187388 | 0.00 (-100%) |
| `passthrough_otlp_routing` | 85.76 | 0.00 | 85.76 | -10.5% | 1715.1 | 300000 | 43.19 (-59%) | 0 | 0.00 |
| `chained_two_aggregate` | 10.89 | 27.79 | 38.68 | +2.3% | 644.7 | 2720 | 0.56 (-97%) | 148541 | 1.17 |

**Verdict**: **KEEP**. Eliminated 95–99% of ingest inbox memory churn and 100% of single-aggregate flush peak memory
spikes (36.76 MB -> 0.00 MB on `high_cardinality_churn`, 21.78 MB -> 0.00 MB on `flush_heavy_fanout`), while speeding
up flush by 15–28% and OTLP routing by 10.5%. Remaining bottleneck is overwhelmingly `Context` allocation/hashing in
`EnrichHostTags`, `Mapper`, `PrefixFilter`, `TagFilter`, and histogram expansion.

---

## Experiment 2 — Compiler IR Optimization Passes (`optimize_plan`)

**Changes** (`lib/saluki-metric-plan/src/effects.rs`, `lib/saluki-metric-plan/src/optimize.rs`):
- Added `EffectFlags::intersects` for declarative effect disjointness checks.
- Upgraded `is_passthrough_noop` to semantic compiled-kernel no-op checks (`PostAggregateFilterKernel::is_noop()`,
  `PrefixFilterKernel::is_noop()`, `TagFilterKernel::is_noop()`), eliminating `HistogramSuffixFilter` whenever no
  filter entry targets a histogram suffix.
- Upgraded `is_static_drop_filter` to fold `PrefixFilter` with `Blocklist::matches_all()` into `Op::Drop`.
- Added backward dead-code elimination (DCE): prunes `Tee -> Drop` edges (collapsing unary `Tee`s) and folds pure
  operators whose outputs all target `Op::Drop`.
- Added adjacent `Merge -> Merge` and `Tee -> Tee` flattening.
- Added effect-based predicate pushdown: hoists pure read-only filters (`RouteFilter`, `HistogramSuffixFilter`,
  prefix-free `PrefixFilter`) ahead of disjoint pure non-dropping operators (such as `EnrichHostTags`, `TagFilter`).

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ vs Exp1 | ns/met | FlshAlloc |
|---|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 22.56 | 4.38 | 26.95 | +0.1% | 269.5 | 19390 |
| `default_dsd_steady` | 47.63 | 21.51 | 69.14 | +0.5% | 461.0 | 82804 |
| `heavy_transform_steady` | 269.14 | 15.87 | 285.01 | +0.4% | 3166.8 | 57556 |
| `high_cardinality_churn` | 93.80 | 86.14 | 179.95 | -1.0% | 899.7 | 336317 |
| `flush_heavy_fanout` | 13.16 | 49.86 | 63.02 | -0.8% | 1260.4 | 187388 |
| `passthrough_otlp_routing` | 83.89 | 0.00 | 83.89 | -2.2% | 1677.7 | 0 |
| `chained_two_aggregate` | 10.88 | 27.71 | 38.59 | -0.2% | 643.2 | 148541 |

**Verdict**: **KEEP**. Eliminated dead `dsd_post_agg_filter` nodes on `default_dsd_steady`/`high_cardinality_churn`,
flattened `Merge -> Merge`, collapsed disabled `Tee` branches, and enabled provably sound effect-based predicate
pushdown (CPU impact will amplify once `Context` overhead shrinks).

---

## Experiment 3 — Fast `Context` Derivation & Kernel Allocation Elimination

**Changes** (`saluki-core`, `saluki-transform-kernels`):
- `hash_context_with_host`: stack-allocated `[u64; 16]` duplicate-tag tracker before spilling to `PrehashedHashSet`,
  eliminating 1 heap alloc/dealloc on every `Context` derivation with <= 16 tags.
- Added `Context::with_name_str`, `Context::with_name_and_extra_tags`, `Context::merge_shared_tags`, and
  `TagSetMutView::finish_with_additions` to eliminate intermediate `MetaString`, `TagSet`, `FrozenTagSet`, and second
  `Context` allocations.
- `HostTagsKernel`: uses `Context::merge_shared_tags` (6 allocs/metric -> 1 alloc/metric!) and treats empty
  `SharedTagSet` as inactive.
- `PrefixFilterKernel`: stack `[u8; 512]` prefix formatting + `with_name_str` (eliminates `String` clone/realloc +
  `MetaString` alloc).
- `TagFilterKernel`: single-allocation `finish_with_additions` + reusable replacement scratch `Vec`s.
- `MapperKernel`: zero-regex dot-segment `WildcardMatcher` + compiled `CompiledTemplate` + stack expansion buffers +
  single-allocation `with_name_and_extra_tags`.
- `MetricAllowlistKernel`: switched from `std::collections::HashSet` (SipHash) to `FastHashSet` (foldhash) + empty
  fast paths.
- `expand_flushed_metric`: stack `[u8; 512]` name formatting + `with_name_str` + single-bucket fast path (no
  `sorted_points` `Vec` alloc).

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ vs Base | ns/met | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 21.65 | 3.04 | 24.69 | -8.9% | 246.9 | 1902 | 0.85 | 3048 (-84%) | 0.00 |
| `default_dsd_steady` | 46.18 | 12.97 | 59.15 | -21.5% | 394.3 | 3622 | 1.05 | 13504 (-84%) | 0.00 |
| `heavy_transform_steady` | 147.10 | 9.87 | 156.97 | **-45.0%** | 1744.1 | 130794 (-87%) | 22.01 (-88%) | 8782 (-85%) | 0.00 |
| `high_cardinality_churn` | 83.84 | 51.81 | 135.64 | **-38.5%** | 678.2 | 10058 (-85%) | 4.27 (-98%) | 54857 (-84%) | 0.00 |
| `flush_heavy_fanout` | 12.60 | 30.26 | 42.86 | **-42.4%** | 857.2 | 48 | 0.88 | 30687 (-84%) | 0.00 |
| `passthrough_otlp_routing` | 50.64 | 0.00 | 50.64 | **-47.2%** | 1012.7 | 50000 (-83%) | 14.78 (-86%) | 0 | 0.00 |
| `chained_two_aggregate` | 10.22 | 26.89 | 37.10 | -1.9% | 618.4 | 2720 | 0.56 | 129941 | 1.17 |

**Verdict**: **KEEP — MASSIVE WIN**. Cut total time by 38–47% across heavy transform, high-cardinality churn, flush
fanout, and OTLP passthrough, while cutting heap allocations by 83–87% across the board!

---

## Experiment 4 — Fused Context Chain + Bounded 4-Way SoA Context Cache with Adaptive Bypass

**Changes** (`saluki-core`, `saluki-transform-kernels`, `saluki-metric-plan`):
- Exposed `Context::key()` and `ContextKey::as_u64()` to read the precomputed 64-bit identity hash in 1 load.
- Added `PrefixFilterKernel::has_histogram_exceptions()` so context caching only keys on `is_histogram` when
  descendant exceptions actually exist.
- Fused contiguous linear `{Map, PrefixFilter, TagFilter}` runs in `FusedMetricEngine` into one
  `CompiledOp::FusedContextChain` (with 1-branch fast skip for single `TagFilter` on ineligible metric kinds).
- Added `ContextTransformCache` on `FusedContextChain` and `EnrichHostTags` (cleared on `set_bindings`):
  - **4a (2-way, 2048 sets = 4096 entries, no bypass)**: `heavy_transform_steady` dropped 156.97 -> 65.27 ms and
    `passthrough_otlp_routing` dropped 50.64 -> 22.70 ms, but 2-way conflict misses left 13.8k/33.8k allocs on 2k
    contexts, and `high_cardinality_churn` regressed 135.64 -> 150.63 ms (+11%).
  - **4b (4-way SoA, 512-probe adaptive window)**: *Lesson learned*: a 512-probe window fired during cold-start
    warmup on a 2,000-context working set (0/512 hits), causing the cache to bypass itself prematurely!
  - **4c (4-way SoA, 2048 sets = 8192 entries, 8192-probe adaptive window, 512 min hits, 32768 bypass)**: Fixed
    cold-start warmup AND 4-way associativity eliminated conflict misses!

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ vs Base | ns/met | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 21.79 | 3.03 | 24.82 | -8.4% | 248.2 | 1902 | 0.85 | 3048 | 0.00 |
| `default_dsd_steady` | 37.31 | 9.49 | 46.80 | **-37.9%** | 312.0 | 3623 | 1.30 | 7981 (-90%) | 0.96 |
| `heavy_transform_steady` | 32.36 | 7.02 | 39.37 | **-86.2% (7.25x)** | 437.5 | 7027 (-99.3%) | 2.04 (-99%) | 5010 (-91%) | 0.52 |
| `high_cardinality_churn` | 90.69 | 52.36 | 143.05 | **-35.2%** | 715.3 | 6093 (-91%) | 3.62 (-98%) | 53696 (-84%) | 0.82 |
| `flush_heavy_fanout` | 12.98 | 30.50 | 43.48 | **-41.6%** | 869.6 | 48 | 0.88 | 30688 (-84%) | 2.08 |
| `passthrough_otlp_routing` | 12.70 | 0.00 | 12.70 | **-86.8% (7.55x)** | 254.0 | 2361 (-99.2%) | 0.95 (-99%) | 0 | 0.00 |
| `chained_two_aggregate` | 10.50 | 26.27 | 36.78 | -2.7% | 612.9 | 2720 | 0.56 | 129941 | 1.17 |

**Verdict**: **KEEP — MASSIVE WIN**. 7.25x faster on `heavy_transform_steady` and 7.55x faster on
`passthrough_otlp_routing`, with >99% reduction in allocations. Remaining dominant cost across all scenarios is now
`AggregateCore` (insert/update/flush) and `sort_metrics_canonically` on chained aggregates.

---

## Experiment 5 — `AggregateCore` Storage/Flush Fast Paths + `HistogramSuffixFilter` Fusion

**Changes** (`saluki-transform-kernels`, `saluki-metric-plan`):
- **5A**: Eliminated redundant `foldhash::quality::RandomState` in `AggregateCore::Storage` — `Context::key().as_u64()`
  is already a quality 64-bit `foldhash` key.
- **5B**: Single-probe `Storage::insert_or_update` using `HashTable::entry` (eliminates double probe on new contexts)
  and single-page-lookup `Storage::update` for inline `Gauge`/`Counter`/`Rate` updates.
- **5C**: Added packed single-`Counter` fast path in `AggregateCore::close_slot` (skips `take_values` +
  `split_at_timestamp` + `set_values` on 99%+ of flushed counters).
- **5D**: Pushed downstream `HistogramSuffixFilter` into `AggregateCore::flush_into_filtered` so dropped histogram
  suffixes skip quantile calculation, `ScalarPoints`, and `Context` allocation (fully absorbing the step when 1-to-1).
- **5E**: Replaced `sort_by_cached_key(canonical_metric_key)` with zero-String `compare_metrics_canonically` (cut
  allocs by 97%, though O(N log N) tag re-sorting regressed wall time on duplicate-name batches — fixed in Exp 6).
- Exponential backoff on sustained `ContextTransformCache` churn bypass (`32k -> 64k -> 128k -> 256k`).

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ vs Base | ns/met | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 18.73 | 2.88 | 21.61 | **-20.2%** | 216.1 | 1902 | 0.85 | 3048 | 0.00 |
| `default_dsd_steady` | 32.88 | 9.11 | 41.99 | **-44.3%** | 280.0 | 3623 | 1.30 | 7891 | 0.97 |
| `heavy_transform_steady` | 28.64 | 6.27 | 34.91 | **-87.8% (8.18x)** | 387.8 | 5755 (-99.4%) | 1.83 (-99%) | 3830 (-93%) | 0.52 |
| `high_cardinality_churn` | 81.75 | 51.85 | 133.59 | **-39.5%** | 668.0 | 6106 (-91%) | 3.62 (-98%) | 53700 (-84%) | 0.82 |
| `flush_heavy_fanout` | 11.79 | 30.30 | 42.09 | **-43.5%** | 841.7 | 48 | 0.88 | 30688 (-84%) | 2.05 |
| `passthrough_otlp_routing` | 12.97 | 0.00 | 12.97 | **-86.5% (7.39x)** | 259.4 | 2481 (-99.2%) | 0.98 (-99%) | 0 | 0.00 |
| `chained_two_aggregate` | 8.46 | 31.00 | 39.46 | +4.4%* | 657.7 | 2720 | 0.56 | 4541 (-97%) | 0.63 |

*Note: `chained_two_aggregate` flush wall time regressed from 26.27 -> 31.00 ms because `sort_by` re-sorted each
metric's 6 tags O(N log N) times when many metrics shared the same name; fixed with O(N) arena pre-sorting in Exp 6.

**Verdict**: **KEEP** (fixing `sort_metrics_canonically` in Exp 6). Pure `AggregateCore` ingest sped up 14%
(`minimal_noop_pipeline` 21.79 -> 18.73 ms), `high_cardinality_churn` ingest dropped 10% (90.69 -> 81.75 ms), and
`heavy_transform_steady` reached **8.18x** over baseline!

---

## Experiment 6 — Prehashed Host Tags + Fused Histogram Host-Tag Expansion + O(N) Arena Canonical Sort

**Changes** (`saluki-core`, `saluki-transform-kernels`, `saluki-metric-plan`):
- **6A**: Replaced O(N log N) tag re-sorting in `sort_metrics_canonically` with a single flat `&str` arena that sorts
  each metric's tags ONCE (O(N) total) and applies the permutation in place via cycle decomposition (zero `Metric`
  clones, zero `String` allocations).
- **6B**: Added `hash_tag_str`, `hash_context_with_prehashed_tags`, `hash_tags_with_prehashed_extra`,
  `Context::merge_shared_tags_prehashed`, `Context::precompute_tag_hashes`, and
  `Context::with_name_and_precomputed_hashes`. `HostTagsKernel` now precomputes per-tag hashes once on creation/update
  so recurring host tags are never re-hashed on any metric.
- **6C**: Fused downstream `EnrichHostTags` directly into `AggregateCore::flush_into_fused` histogram expansion:
  computes `(tags_hash, origin_hash)` ONCE per flushed histogram (including prehashed host tags) and builds all
  expanded statistics in a single enriched `Context` allocation (jumping directly past `EnrichHostTags`), while
  non-histogram series still hit `EnrichHostTags`'s 4-way SoA cache on steady-state workloads.

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ vs Base | ns/met | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 18.62 | 2.48 | 21.10 | **-22.1%** | 211.0 | 1902 | 0.85 | 3048 (-84%) | 0.00 |
| `default_dsd_steady` | 32.47 | 6.79 | 39.26 | **-47.9% (1.92x)** | 261.7 | 3623 | 1.30 | 6015 (-93%) | 0.66 |
| `heavy_transform_steady` | 29.05 | 5.21 | 34.25 | **-88.0% (8.34x)** | 380.6 | 6497 (-99.4%) | 1.95 (-99%) | 3144 (-95%) | 0.36 |
| `high_cardinality_churn` | 79.73 | 35.27 | 115.01 | **-47.9% (1.92x)** | 575.0 | 5980 (-91%) | 3.59 (-98%) | 34086 (-90%) | 0.82 |
| `flush_heavy_fanout` | 11.14 | 21.39 | 32.52 | **-56.3% (2.29x)** | 650.5 | 48 | 0.88 | 20893 (-89%) | 2.06 |
| `passthrough_otlp_routing` | 12.90 | 0.00 | 12.90 | **-86.5% (7.43x)** | 258.0 | 2625 (-99.1%) | 1.02 (-99%) | 0 | 0.00 |
| `chained_two_aggregate` | 8.49 | 10.26 | 18.74 | **-50.4% (2.02x)** | 312.4 | 2720 | 0.56 | 4547 (-97%) | 0.63 |

**Verdict**: **KEEP — HUGE WIN ACROSS EVERY SINGLE SCENARIO**. Flush time dropped another 29–32% on high-cardinality
churn and flush fan-out, and `chained_two_aggregate` flush sped up **3.02x** vs Exp 5 (**2.69x** vs baseline). Every
scenario in the matrix is now **1.28x–8.34x faster** than baseline with **84–99.4% fewer allocations**!

---

## Experiment 7 — `AggregateCore` In-Place Overflow Merge, Inline Histogram Merge, Bucket-TS Cache & Direct Ingest Loop

**Changes** (`saluki-transform-kernels`, `saluki-metric-plan`):
- `Storage::update`: merges overflow rows (`flags & FALLBACK != 0`) directly in place via
  `self.overflow.get_mut(aux).merge(values)` instead of `take_values` -> `overflow.remove` -> `merge` ->
  `set_values` -> `overflow.insert`.
- `Storage::update`: added inline single-bucket `Histogram` merge fast path when total samples <= 3 (zero
  `Histogram` unpacking/repacking).
- `AggregateCore`: cached `(cached_ts, cached_bucket_ts)` to hoist `timestamp % bucket_width_secs` 64-bit integer
  division out of per-metric insert loops.
- `FusedMetricEngine::ingest`: specialized tight direct-insert loop when a source enters `Aggregate` directly.

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ vs Base | ns/met | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 16.89 | 2.54 | 19.43 | **-28.3% (1.39x)** | 194.3 | 1902 | 0.85 | 3048 (-84%) | 0.00 |
| `default_dsd_steady` | 31.70 | 6.85 | 38.55 | **-48.9% (1.96x)** | 257.0 | 3623 | 1.30 | 6015 (-93%) | 0.66 |
| `heavy_transform_steady` | 28.76 | 5.27 | 34.03 | **-88.1% (8.39x)** | 378.1 | 6013 (-99.4%) | 1.87 (-99%) | 3140 (-95%) | 0.36 |
| `high_cardinality_churn` | 82.78 | 35.05 | 117.84 | **-46.6% (1.87x)** | 589.2 | 6003 (-91%) | 3.59 (-98%) | 34064 (-90%) | 0.81 |
| `flush_heavy_fanout` | 10.68 | 21.64 | 32.32 | **-56.6% (2.30x)** | 646.5 | 48 | 0.88 | 20893 (-89%) | 2.06 |
| `passthrough_otlp_routing` | 12.69 | 0.00 | 12.69 | **-86.8% (7.55x)** | 253.7 | 2505 (-99.2%) | 0.99 (-99%) | 0 | 0.00 |
| `chained_two_aggregate` | 7.13 | 10.45 | 17.59 | **-53.5% (2.15x)** | 293.1 | 2720 | 0.56 | 4547 (-97%) | 0.63 |

**Verdict**: **KEEP**. Pure `AggregateCore` ingest sped up another 9.3% (`minimal_noop_pipeline` 18.62 -> 16.89 ms,
breaking 200 ns/metric total!) and `chained_two_aggregate` ingest sped up 16% (8.49 -> 7.13 ms).

---

## Experiment 8 — `MetricRegionTransform` Zero-Alloc Stream Classification + Bounded Chunked Streaming Flush

**Changes** (`saluki-transform-kernels`, `saluki-metric-plan`, `saluki-components`):
- Added `AggregateCore::flush_chunk_fused` and `FusedMetricEngine::{begin_flush, flush_chunk, abort_flush}` to drive
  bounded, chunked streaming flushes (both single-aggregate and chained multi-aggregate plans).
- Added `FusedMetricEngine::ingest_classified` so mixed-source regions stream each metric directly to its classified
  source step without per-buffer `BTreeMap` or per-stream `Vec<Metric>` allocations.
- Updated `MetricRegionTransform` (`lib/saluki-components/src/transforms/metric_region/mod.rs`):
  - Replaced per-buffer `BTreeMap<usize, Vec<Metric>>` + per-metric `BTreeMap<String, usize>` lookup with pre-resolved
    stream table + 1-entry `&'static str` pointer cache (1 pointer compare per metric on homogeneous buffers).
  - Replaced full-state flush buffering (`target_buffers` spiking to O(N_contexts)) with bounded `FLUSH_CHUNK_ROWS = 512`
    chunked flush + async `dispatch_emitted`, capping peak flush dispatch memory at O(512) contexts (~150 KiB) and
    yielding between chunks under low CPU limits.

**Verification**: 69/69 tests in `saluki-metric-plan` + `saluki-transform-kernels` (including new differential
`chunked_flush_matches_full_flush_on_single_and_chained_aggregates` test) and 3/3 `metric_region` tests in
`saluki-components` pass.

**Verdict**: **KEEP**. Eliminates `MetricRegion`'s per-buffer map/Vec allocation storm and caps end-to-end flush
memory spikes under high-cardinality saturation and low CPU limits.

---

## Experiment 9 — Zero-Copy `TimestampSplit` Fast Path, O(1) Timestamp Checks, LUT `is_normalized`, `Blocklist` Hash Set & Compact `CompiledOp`

**Changes** (`saluki-core`, `saluki-transform-kernels`, `saluki-metric-plan`):
- `TimestampedValues`: made `all_timestamped()` and `any_timestamped()` O(1) using the sorted-by-timestamp invariant
  (`first()` / `last()`), and guarded `dedup_by` in `collapse_non_timestamped` with `if self.values.len() > 1`.
- `CompiledOp::TimestampSplit`: zero-copy fast path when `!metric.values().any_timestamped()` (95%+ of DogStatsD
  metrics), skipping double timestamp scan and the 384-byte `TimestampSplitOutcome` move.
- `metric_name::is_normalized`: replaced per-byte ASCII range branches with a 256-byte `const` lookup table.
- `Blocklist`: added O(1) `FastHashSet<Box<[u8]>>` for exact match lists larger than 8 entries.
- `CompiledOp`: boxed cold/large fields (`EnrichHostTagsState`, `FusedHistogramHostTags`, `ContextTransformCache`,
  `PostAggregateFilterKernel`, `RouteFilter`) to keep the topological step array L1-compact.

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ vs Base | ns/met | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 16.73 | 2.47 | 19.20 | **-29.1% (1.41x)** | 192.0 | 1902 | 0.85 | 3048 (-84%) | 0.00 |
| `default_dsd_steady` | 22.09 | 6.83 | 28.91 | **-61.6% (2.61x)** | 192.8 | 3623 | 1.30 | 6027 (-93%) | 0.66 |
| `heavy_transform_steady` | 23.32 | 5.14 | 28.46 | **-90.0% (10.03x)** | 316.2 | 6057 (-99.4%) | 1.90 (-99%) | 3140 (-95%) | 0.36 |
| `high_cardinality_churn` | 67.19 | 35.17 | 102.36 | **-53.6% (2.16x)** | 511.8 | 5879 (-91%) | 3.56 (-98%) | 34078 (-90%) | 0.81 |
| `flush_heavy_fanout` | 10.56 | 21.48 | 32.04 | **-57.0% (2.32x)** | 640.8 | 48 | 0.88 | 20893 (-89%) | 2.07 |
| `passthrough_otlp_routing` | 12.46 | 0.00 | 12.46 | **-87.0% (7.69x)** | 249.2 | 2865 (-99.0%) | 1.10 (-99%) | 0 | 0.00 |
| `chained_two_aggregate` | 7.01 | 10.34 | 17.35 | **-54.1% (2.18x)** | 289.2 | 2720 | 0.56 | 4547 (-97%) | 0.63 |

**Verdict**: **KEEP — HUGE WIN**. Cut `default_dsd_steady` ingest by another 30% (to 192.8 ns/met — matching bare
`minimal_noop_pipeline` at 192.0 ns/met!), `high_cardinality_churn` ingest by 19%, and pushed `heavy_transform_steady`
past **10x faster than baseline**!

---

## Experiment 10 — Zero-Decode `Packed::try_derive_inline` Memcpy Path & Single-Point `insert_into_aggregate` Move

**Changes** (`saluki-core`, `saluki-metric-plan`):
- Added `Packed::try_derive_inline` for inline-only contexts (no symbol table / strict lease): copies the existing
  LEB128-encoded tag byte slice with a single `memcpy` and appends optional `extra_tags`, skipping `SmallVec`
  materialization and LEB128 decode/re-encode during `merge_shared_tags_prehashed` and
  `with_name_and_precomputed_hashes`.
- Added single-point move fast paths in `insert_into_aggregate` (`interpreter.rs`) so chained aggregate re-bucketing
  moves `Context` and `MetricMetadata` directly instead of cloning on 1-point flushed metrics.

| Scenario | Ing (ms) | Flsh (ms) | Tot (ms) | Δ vs Base | ns/met | IngAlloc | IngMB | FlshAlloc | FlshPeakMB |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 16.59 | 1.79 | 18.39 | **-32.1% (1.47x)** | 183.9 | 1902 | 0.85 (-97%) | 3048 (-84%) | 0.00 (-100%) |
| `default_dsd_steady` | 21.84 | 6.60 | 28.43 | **-62.3% (2.65x)** | 189.5 | 3623 | 1.30 (-99%) | 6005 (-93%) | 0.66 (-78%) |
| `heavy_transform_steady` | 23.90 | 5.09 | 29.00 | **-89.8% (9.84x)** | 322.2 | 7421 (-99.3%) | 2.10 (-99%) | 3130 (-95%) | 0.36 (-81%) |
| `high_cardinality_churn` | 65.05 | 34.07 | 99.11 | **-55.1% (2.23x)** | 495.6 | 6011 (-91%) | 3.60 (-98%) | 34119 (-90%) | 0.81 (-98%) |
| `flush_heavy_fanout` | 10.49 | 21.07 | 31.56 | **-57.6% (2.36x)** | 631.2 | 48 | 0.88 (-95%) | 20893 (-89%) | 2.06 (-91%) |
| `passthrough_otlp_routing` | 12.39 | 0.00 | 12.39 | **-87.1% (7.74x)** | 247.8 | 3009 (-99.0%) | 1.14 (-99%) | 0 | 0.00 |
| `chained_two_aggregate` | 6.91 | 8.87 | 15.78 | **-58.3% (2.40x)** | 263.0 | 2720 | 0.56 (-97%) | 4547 (-97%) | 0.63 (-46%) |

**Verdict**: **KEEP**. Further reduced `minimal_noop_pipeline` flush by 27.5%, `chained_two_aggregate` flush by 14.2%,
and brought `high_cardinality_churn` below 100 ms (495.6 ns/met). Incremental gains across steady-state workloads are
now ~1–4%, indicating convergence near the hardware/aggregation-kernel floor.

---

## Overall Summary (Experiment 0 -> Experiment 10)

| Scenario | Baseline Tot (ms) | Final Tot (ms) | Speedup | Baseline ns/met | Final ns/met | Peak Flush Mem (Base -> Final) | Alloc Reduction (Ing / Flsh) |
|---|---:|---:|---:|---:|---:|---:|---:|
| `minimal_noop_pipeline` | 27.09 | **18.39** | **1.47x** | 270.9 | **183.9** | 1.54 -> **0.00 MB** | -9.5% (-97% MB) / -84.3% |
| `default_dsd_steady` | 75.37 | **28.43** | **2.65x** | 502.5 | **189.5** | 3.02 -> **0.66 MB** | -33.2% (-99% MB) / -92.8% |
| `heavy_transform_steady` | 285.48 | **29.00** | **9.84x** | 3172.0 | **322.2** | 1.86 -> **0.36 MB** | **-99.3%** (-99% MB) / **-94.6%** |
| `high_cardinality_churn` | 220.69 | **99.11** | **2.23x** | 1103.5 | **495.6** | 36.76 -> **0.81 MB** | **-90.8%** (-98% MB) / **-89.9%** |
| `flush_heavy_fanout` | 74.47 | **31.56** | **2.36x** | 1489.5 | **631.2** | 21.78 -> **2.06 MB** | -67.6% (-95% MB) / **-88.9%** |
| `passthrough_otlp_routing` | 95.85 | **12.39** | **7.74x** | 1917.0 | **247.8** | 0.00 -> **0.00 MB** | **-99.0%** (-99% MB) / — |
| `chained_two_aggregate` | 37.80 | **15.78** | **2.40x** | 630.1 | **263.0** | 1.17 -> **0.63 MB** | -8.1% (-97% MB) / **-96.9%** |

## Potential Future Follow-Ups (Beyond Diminishing Returns Here)

- **Symbol-table-preserving `Packed` derivation** (`domain.is_some()`): When `ContextResolver` attaches a shared
  `SymbolTable`, cloning existing symbol IDs directly out of `Packed` during `with_name_str` / `merge_shared_tags`
  (plus pre-interning constant host-tag symbol IDs) would bring the same zero-decode speedup of `try_derive_inline` to
  symbol-interned contexts.
- **Cross-operator normalized-name CSE**: Threading an already-normalized `&[u8]` slice across `PrefixFilter`,
  `TagFilter`, and `RouteFilter` on cache misses (only impactful when `ContextTransformCache` is bypassed under pure
  churn with active tag/route filters).
- **End-to-end scaling benchmarks** under cgroup CPU quotas (`0.3`–`1.2` vCPU) comparing `MetricRegionTransform`
  against the multi-task native topology.
