//! Deterministic CPU, allocation, and peak-memory profiling suite for `FusedMetricEngine`.
//!
//! Measures wall-clock throughput (ns/metric, M metrics/s), exact heap allocations, bytes allocated, and peak live
//! heap bytes across 7 realistic production-shaped workloads covering steady-state saturation, heavy transform
//! pipelines, high-cardinality churn, flush-heavy fan-out, passthrough OTLP routing, minimal no-op plans, and chained
//! multi-aggregate roll-ups.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::HashMap,
    hint::black_box,
    num::NonZeroU64,
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

use saluki_core::data_model::{
    event::metric::{context::Context, Metric},
    tags::{SharedTagSet, Tag, TagSet},
};
use saluki_metric_plan::{
    ir::{MetricPlan, Op, RouteFilterKind, SPLIT_TIMESTAMPED_PORT, SPLIT_UNTIMESTAMPED_PORT},
    validate_plan, FusedMetricEngine, RuntimeBindings,
};
use saluki_transform_kernels::{
    filterlist::{MetricNameFilter, MetricPrefixRule},
    histogram::HistogramConfiguration,
    mapper::{DogStatsDMapperProfile, DogStatsDMetricMapping},
    routing_filter::MetricMirroring,
    tag_filter::{FilterAction, MetricTagFilterEntry, MetricTagValueAllowlistEntry, TagValueMismatchAction},
};

struct TrackingAllocator;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn record_alloc(size: usize) {
    ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
    ALLOC_BYTES.fetch_add(size, Ordering::Relaxed);
    let live = LIVE_BYTES.fetch_add(size, Ordering::Relaxed) + size;
    let mut peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
    while live > peak {
        match PEAK_LIVE_BYTES.compare_exchange_weak(peak, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => peak = actual,
        }
    }
}

#[inline]
fn record_dealloc(size: usize) {
    LIVE_BYTES.fetch_sub(size, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        record_dealloc(layout.size());
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                let live = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
                let mut peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
                while live > peak {
                    match PEAK_LIVE_BYTES.compare_exchange_weak(peak, live, Ordering::Relaxed, Ordering::Relaxed) {
                        Ok(_) => break,
                        Err(actual) => peak = actual,
                    }
                }
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static GLOBAL: TrackingAllocator = TrackingAllocator;

#[derive(Clone, Copy, Debug)]
struct AllocSnapshot {
    allocs: usize,
    bytes: usize,
    peak_delta: usize,
}

fn reset_peak() -> (usize, usize, usize) {
    let live = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_LIVE_BYTES.store(live, Ordering::Relaxed);
    (
        ALLOC_COUNT.load(Ordering::Relaxed),
        ALLOC_BYTES.load(Ordering::Relaxed),
        live,
    )
}

fn snapshot_since(start: (usize, usize, usize)) -> AllocSnapshot {
    let allocs = ALLOC_COUNT.load(Ordering::Relaxed).saturating_sub(start.0);
    let bytes = ALLOC_BYTES.load(Ordering::Relaxed).saturating_sub(start.1);
    let peak = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
    AllocSnapshot {
        allocs,
        bytes,
        peak_delta: peak.saturating_sub(start.2),
    }
}

fn make_contexts(count: usize, names: &[&str], tags_per_ctx: usize) -> Vec<Context> {
    let envs = ["prod", "staging", "dev", "canary"];
    let regions = ["us-east-1", "us-west-2", "eu-west-1", "ap-south-1"];
    let services = [
        "checkout",
        "payments",
        "auth",
        "search",
        "catalog",
        "billing",
        "orders",
        "inventory",
    ];
    let statuses = ["200", "201", "400", "404", "500", "503"];

    (0..count)
        .map(|i| {
            let name = names[i % names.len()];
            let mut tags = TagSet::with_capacity(tags_per_ctx);
            if tags_per_ctx >= 1 {
                tags.insert_tag(format!("env:{}", envs[i % envs.len()]).as_str());
            }
            if tags_per_ctx >= 2 {
                tags.insert_tag(format!("region:{}", regions[(i / 4) % regions.len()]).as_str());
            }
            if tags_per_ctx >= 3 {
                tags.insert_tag(format!("service:{}", services[(i / 16) % services.len()]).as_str());
            }
            if tags_per_ctx >= 4 {
                tags.insert_tag(format!("status:{}", statuses[(i / 3) % statuses.len()]).as_str());
            }
            if tags_per_ctx >= 5 {
                tags.insert_tag(format!("ephemeral:{}", i % 17).as_str());
            }
            for t in 5..tags_per_ctx {
                tags.insert_tag(format!("dim{t}:val{}", (i + t * 31) % 64).as_str());
            }
            Context::from_parts(name.to_string(), tags)
        })
        .collect()
}

fn make_mixed_batches(
    contexts: &[Context], total_metrics: usize, batch_size: usize, include_timestamped: bool,
) -> Vec<Vec<Metric>> {
    let mut batches = Vec::with_capacity(total_metrics.div_ceil(batch_size));
    let mut remaining = total_metrics;
    let mut seq = 0usize;
    while remaining > 0 {
        let len = remaining.min(batch_size);
        let mut batch = Vec::with_capacity(len);
        for _ in 0..len {
            let ctx = contexts[seq % contexts.len()].clone();
            let r = seq % 20;
            let metric = if include_timestamped && r == 19 {
                Metric::gauge(ctx, (1_700_000_000u64, (seq % 100) as f64))
            } else if r < 9 {
                Metric::counter(ctx, 1.0)
            } else if r < 15 {
                Metric::gauge(ctx, (seq % 500) as f64)
            } else if r < 18 {
                Metric::histogram(ctx, ((seq % 200) + 1) as f64)
            } else {
                Metric::distribution(ctx, ((seq % 200) + 1) as f64)
            };
            batch.push(metric);
            seq += 1;
        }
        batches.push(batch);
        remaining -= len;
    }
    batches
}

fn host_tags_binding() -> SharedTagSet {
    SharedTagSet::from_iter([
        Tag::from("host:ip-10-0-1-42"),
        Tag::from("availability-zone:us-east-1a"),
        Tag::from("instance-type:c6g.4xlarge"),
        Tag::from("kube_cluster_name:prod-us-east-1"),
        Tag::from("team:platform"),
        Tag::from("tier:backend"),
    ])
}

#[allow(clippy::too_many_arguments)]
fn build_production_plan(
    mapper_profiles: Vec<DogStatsDMapperProfile>, metric_prefix: &str, filter: MetricNameFilter,
    split_timestamps: bool, tag_entries: Vec<MetricTagFilterEntry>, tag_values: Vec<MetricTagValueAllowlistEntry>,
    host_tags_enabled: bool, routing_names: Vec<String>, mrf_enabled: bool, af_names: Vec<String>, include_otlp: bool,
) -> MetricPlan {
    let mut b = MetricPlan::builder()
        .node(
            "dsd_in",
            Op::Source {
                stream: "dogstatsd".to_string(),
            },
        )
        .node(
            "dsd_mapper",
            Op::Map {
                profiles: mapper_profiles,
            },
        )
        .node(
            "dsd_prefix_filter",
            Op::PrefixFilter {
                metric_prefix: metric_prefix.to_string(),
                metric_prefix_blocklist: vec!["datadog.".to_string(), "system.".to_string()],
                filter: filter.clone(),
            },
        )
        .node(
            "dsd_tag_filter",
            Op::TagFilter {
                entries: tag_entries,
                value_allowlists: tag_values,
            },
        )
        .node(
            "dsd_agg",
            Op::Aggregate {
                window_duration_secs: NonZeroU64::new(10).unwrap(),
                context_limit: 500_000,
                counter_expiry_secs: 300,
                flush_open_windows: true,
                histogram: HistogramConfiguration::default(),
            },
        )
        .node(
            "dsd_post_agg_filter",
            Op::HistogramSuffixFilter {
                filter,
                histogram_aggregates: vec![
                    "max".to_string(),
                    "median".to_string(),
                    "avg".to_string(),
                    "count".to_string(),
                ],
                histogram_percentiles: vec!["0.95".to_string()],
            },
        )
        .edge("dsd_in", "dsd_mapper")
        .edge("dsd_mapper", "dsd_prefix_filter");

    let dsd_tail = if split_timestamps {
        b = b
            .node("dsd_split", Op::TimestampSplit)
            .node("dsd_rejoin", Op::Merge)
            .edge("dsd_prefix_filter", "dsd_split")
            .edge_port("dsd_split", SPLIT_UNTIMESTAMPED_PORT, "dsd_tag_filter")
            .edge("dsd_tag_filter", "dsd_agg")
            .edge("dsd_agg", "dsd_rejoin")
            .edge_port("dsd_split", SPLIT_TIMESTAMPED_PORT, "dsd_rejoin")
            .edge("dsd_rejoin", "dsd_post_agg_filter");
        "dsd_post_agg_filter"
    } else {
        b = b
            .edge("dsd_prefix_filter", "dsd_tag_filter")
            .edge("dsd_tag_filter", "dsd_agg")
            .edge("dsd_agg", "dsd_post_agg_filter");
        "dsd_post_agg_filter"
    };

    let mut tail = if include_otlp {
        b = b
            .node(
                "otlp_in",
                Op::Source {
                    stream: "otlp".to_string(),
                },
            )
            .node("all_merge", Op::Merge)
            .edge(dsd_tail, "all_merge")
            .edge("otlp_in", "all_merge");
        "all_merge"
    } else {
        dsd_tail
    };

    if host_tags_enabled {
        b = b
            .node(
                "host_tags",
                Op::EnrichHostTags {
                    binding: "host_tags".to_string(),
                },
            )
            .edge(tail, "host_tags");
        tail = "host_tags";
    }

    let has_fanout = !routing_names.is_empty() || mrf_enabled || !af_names.is_empty();
    if has_fanout {
        b = b
            .node("fanout", Op::Tee)
            .edge(tail, "fanout")
            .node(
                "primary_out",
                Op::Emit {
                    target: "primary".to_string(),
                },
            )
            .edge("fanout", "primary_out");
        if !routing_names.is_empty() {
            b = b
                .node(
                    "routing_0_filter",
                    Op::RouteFilter {
                        kind: RouteFilterKind::Allowlist {
                            names: routing_names,
                            prefixes: vec!["billing.".to_string()],
                        },
                    },
                )
                .node(
                    "routing_0_out",
                    Op::Emit {
                        target: "routing_0".to_string(),
                    },
                )
                .edge("fanout", "routing_0_filter")
                .edge("routing_0_filter", "routing_0_out");
        }
        if mrf_enabled {
            b = b
                .node(
                    "mrf_filter",
                    Op::RouteFilter {
                        kind: RouteFilterKind::Mirroring {
                            enabled: true,
                            policy: MetricMirroring {
                                enabled: false,
                                allowlist: vec![],
                            },
                            signal_binding: Some("mrf".to_string()),
                        },
                    },
                )
                .node(
                    "mrf_out",
                    Op::Emit {
                        target: "mrf".to_string(),
                    },
                )
                .edge("fanout", "mrf_filter")
                .edge("mrf_filter", "mrf_out");
        }
        if !af_names.is_empty() {
            b = b
                .node(
                    "af_filter",
                    Op::RouteFilter {
                        kind: RouteFilterKind::SeriesAllowlist {
                            enabled: true,
                            metrics: af_names,
                        },
                    },
                )
                .node(
                    "af_out",
                    Op::Emit {
                        target: "af".to_string(),
                    },
                )
                .edge("fanout", "af_filter")
                .edge("af_filter", "af_out");
        }
    } else {
        b = b
            .node(
                "primary_out",
                Op::Emit {
                    target: "primary".to_string(),
                },
            )
            .edge(tail, "primary_out");
    }

    b.build()
}

struct ScenarioResult {
    name: &'static str,
    emitted: usize,
    ingest_ms: f64,
    flush_ms: f64,
    total_ms: f64,
    ns_per_metric: f64,
    ingest_alloc: AllocSnapshot,
    flush_alloc: AllocSnapshot,
}

fn run_scenario(
    name: &'static str, plan: &MetricPlan, bindings: RuntimeBindings, stream: &str, batches_template: &[Vec<Metric>],
    warmup_rounds: usize, timed_rounds: usize,
) -> ScenarioResult {
    let validated = validate_plan(plan).expect("valid benchmark plan");
    let total_metrics: usize = batches_template.iter().map(Vec::len).sum();

    // Warmup runs on fresh engine to stabilize CPU frequency / allocator.
    for _ in 0..warmup_rounds {
        let mut engine = FusedMetricEngine::compile(&validated, bindings.clone()).unwrap();
        let s_idx = engine.stream_index(stream).unwrap();
        let mut emitted = 0usize;
        for batch in batches_template {
            let owned = batch.clone();
            engine.ingest(s_idx, 1_700_000_012, owned, |t, m| {
                emitted += 1;
                black_box((t, m));
            });
        }
        engine.flush(1_700_000_020, false, |t, m| {
            emitted += 1;
            black_box((t, m));
        });
        black_box(emitted);
    }

    let mut ingest_times = Vec::with_capacity(timed_rounds);
    let mut flush_times = Vec::with_capacity(timed_rounds);
    let mut last_ingest_alloc = AllocSnapshot {
        allocs: 0,
        bytes: 0,
        peak_delta: 0,
    };
    let mut last_flush_alloc = AllocSnapshot {
        allocs: 0,
        bytes: 0,
        peak_delta: 0,
    };
    let mut last_emitted = 0usize;

    for _ in 0..timed_rounds {
        let mut engine = FusedMetricEngine::compile(&validated, bindings.clone()).unwrap();
        let s_idx = engine.stream_index(stream).unwrap();

        // Pre-clone batches OUTSIDE the timed and allocation-tracked section!
        let batches: Vec<Vec<Metric>> = batches_template.to_vec();

        let mut emitted = 0usize;
        let alloc_start = reset_peak();
        let t0 = Instant::now();
        for batch in batches {
            engine.ingest(s_idx, 1_700_000_012, batch, |t, m| {
                emitted += 1;
                black_box((t, m));
            });
        }
        let ingest_dur = t0.elapsed();
        last_ingest_alloc = snapshot_since(alloc_start);

        let flush_alloc_start = reset_peak();
        let t1 = Instant::now();
        engine.flush(1_700_000_020, false, |t, m| {
            emitted += 1;
            black_box((t, m));
        });
        let flush_dur = t1.elapsed();
        last_flush_alloc = snapshot_since(flush_alloc_start);

        ingest_times.push(ingest_dur.as_secs_f64() * 1000.0);
        flush_times.push(flush_dur.as_secs_f64() * 1000.0);
        last_emitted = emitted;
    }

    ingest_times.sort_by(|a, b| a.total_cmp(b));
    flush_times.sort_by(|a, b| a.total_cmp(b));
    let ingest_ms = ingest_times[ingest_times.len() / 2];
    let flush_ms = flush_times[flush_times.len() / 2];
    let total_ms = ingest_ms + flush_ms;
    let ns_per_metric = (total_ms * 1_000_000.0) / (total_metrics as f64);

    ScenarioResult {
        name,
        emitted: last_emitted,
        ingest_ms,
        flush_ms,
        total_ms,
        ns_per_metric,
        ingest_alloc: last_ingest_alloc,
        flush_alloc: last_flush_alloc,
    }
}

fn run_multi_window_scenario(
    name: &'static str, plan: &MetricPlan, bindings: RuntimeBindings, stream: &str, batches_template: &[Vec<Metric>],
    windows: usize, timed_rounds: usize,
) -> ScenarioResult {
    let validated = validate_plan(plan).expect("valid benchmark plan");
    let total_metrics: usize = batches_template.iter().map(Vec::len).sum::<usize>() * windows;

    let mut ingest_times = Vec::with_capacity(timed_rounds);
    let mut flush_times = Vec::with_capacity(timed_rounds);
    let mut last_ingest_alloc = AllocSnapshot {
        allocs: 0,
        bytes: 0,
        peak_delta: 0,
    };
    let mut last_flush_alloc = AllocSnapshot {
        allocs: 0,
        bytes: 0,
        peak_delta: 0,
    };
    let mut last_emitted = 0usize;

    for _ in 0..timed_rounds {
        let mut engine = FusedMetricEngine::compile(&validated, bindings.clone()).unwrap();
        let s_idx = engine.stream_index(stream).unwrap();

        let all_windows: Vec<Vec<Vec<Metric>>> = (0..windows).map(|_| batches_template.to_vec()).collect();

        let mut ingest_ns = 0u128;
        let mut flush_ns = 0u128;
        let mut ingest_allocs = 0usize;
        let mut ingest_bytes = 0usize;
        let mut ingest_peak = 0usize;
        let mut flush_allocs = 0usize;
        let mut flush_bytes = 0usize;
        let mut flush_peak = 0usize;
        let mut emitted = 0usize;

        for (w, batches) in all_windows.into_iter().enumerate() {
            let ts = 1_700_000_012 + (w as u64) * 10;
            let flush_ts = 1_700_000_020 + (w as u64) * 10;

            let a0 = reset_peak();
            let t0 = Instant::now();
            for batch in batches {
                engine.ingest(s_idx, ts, batch, |t, m| {
                    emitted += 1;
                    black_box((t, m));
                });
            }
            ingest_ns += t0.elapsed().as_nanos();
            let snap = snapshot_since(a0);
            ingest_allocs += snap.allocs;
            ingest_bytes += snap.bytes;
            ingest_peak = ingest_peak.max(snap.peak_delta);

            let a1 = reset_peak();
            let t1 = Instant::now();
            engine.flush(flush_ts, false, |t, m| {
                emitted += 1;
                black_box((t, m));
            });
            flush_ns += t1.elapsed().as_nanos();
            let fsnap = snapshot_since(a1);
            flush_allocs += fsnap.allocs;
            flush_bytes += fsnap.bytes;
            flush_peak = flush_peak.max(fsnap.peak_delta);
        }

        ingest_times.push((ingest_ns as f64) / 1_000_000.0);
        flush_times.push((flush_ns as f64) / 1_000_000.0);
        last_ingest_alloc = AllocSnapshot {
            allocs: ingest_allocs,
            bytes: ingest_bytes,
            peak_delta: ingest_peak,
        };
        last_flush_alloc = AllocSnapshot {
            allocs: flush_allocs,
            bytes: flush_bytes,
            peak_delta: flush_peak,
        };
        last_emitted = emitted;
    }

    ingest_times.sort_by(|a, b| a.total_cmp(b));
    flush_times.sort_by(|a, b| a.total_cmp(b));
    let ingest_ms = ingest_times[ingest_times.len() / 2];
    let flush_ms = flush_times[flush_times.len() / 2];
    let total_ms = ingest_ms + flush_ms;
    let ns_per_metric = (total_ms * 1_000_000.0) / (total_metrics as f64);

    ScenarioResult {
        name,
        emitted: last_emitted,
        ingest_ms,
        flush_ms,
        total_ms,
        ns_per_metric,
        ingest_alloc: last_ingest_alloc,
        flush_alloc: last_flush_alloc,
    }
}

fn main() {
    println!(
        "{:<24} | {:>8} | {:>8} | {:>8} | {:>8} | {:>8} | {:>10} | {:>10} | {:>10} | {:>10}",
        "Scenario",
        "Ing(ms)",
        "Flsh(ms)",
        "Tot(ms)",
        "ns/met",
        "Emitted",
        "IngAlloc",
        "IngMB",
        "FlshAlloc",
        "FlshPeakMB"
    );
    println!("{}", "-".repeat(132));

    let print_res = |r: &ScenarioResult| {
        println!(
            "{:<24} | {:>8.2} | {:>8.2} | {:>8.2} | {:>8.1} | {:>8} | {:>10} | {:>10.2} | {:>10} | {:>10.2}",
            r.name,
            r.ingest_ms,
            r.flush_ms,
            r.total_ms,
            r.ns_per_metric,
            r.emitted,
            r.ingest_alloc.allocs,
            (r.ingest_alloc.bytes as f64) / (1024.0 * 1024.0),
            r.flush_alloc.allocs,
            (r.flush_alloc.peak_delta as f64) / (1024.0 * 1024.0),
        );
    };

    // 1. minimal_noop_pipeline: bare DogStatsD -> Aggregate -> Emit (tests pure engine + AggregateCore overhead).
    {
        let names = [
            "http.requests",
            "http.latency",
            "db.query.time",
            "cache.hits",
            "cache.misses",
            "queue.depth",
            "worker.busy",
            "rpc.calls",
        ];
        let ctxs = make_contexts(5_000, &names, 8);
        let batches = make_mixed_batches(&ctxs, 100_000, 1_000, false);
        let plan = build_production_plan(
            vec![],
            "",
            MetricNameFilter::default(),
            false,
            vec![],
            vec![],
            false,
            vec![],
            false,
            vec![],
            false,
        );
        let res = run_scenario(
            "minimal_noop_pipeline",
            &plan,
            RuntimeBindings::default(),
            "dogstatsd",
            &batches,
            1,
            5,
        );
        print_res(&res);
    }

    // 2. default_dsd_steady: realistic default production DogStatsD with host tags, no-agg split,
    //    filterlist (non-histogram entries), routing + inactive MRF signal, 3 windows of 50k metrics.
    {
        let names = [
            "http.requests",
            "http.latency",
            "db.query.time",
            "cache.hits",
            "cache.misses",
            "queue.depth",
            "worker.busy",
            "rpc.calls",
            "datadog.agent.running",
            "blocked.noise",
        ];
        let ctxs = make_contexts(2_000, &names, 8);
        let batches = make_mixed_batches(&ctxs, 50_000, 1_000, true);
        let filter = MetricNameFilter {
            values: vec![
                "blocked.noise".to_string(),
                "debug.trace".to_string(),
                "internal.unused".to_string(),
                "legacy.counter".to_string(),
                "tmp.gauge".to_string(),
            ],
            match_prefix: false,
            prefix_rules: vec![],
        };
        let plan = build_production_plan(
            vec![],
            "",
            filter,
            true,
            vec![],
            vec![],
            true,
            vec!["http.requests".to_string()],
            true,
            vec!["worker.busy".to_string()],
            true,
        );
        let bindings = RuntimeBindings::default().with_host_tags("host_tags", host_tags_binding());
        let res = run_multi_window_scenario("default_dsd_steady", &plan, bindings, "dogstatsd", &batches, 3, 5);
        print_res(&res);
    }

    // 3. heavy_transform_steady: mapper (wildcard + regex) + namespace prefix + blocklist + histogram exception +
    //    tag filter + tag value allowlist + host tags + 4 active output branches, 3 windows of 30k metrics.
    {
        let names = [
            "raw.job.billing.duration",
            "raw.job.ingest.duration",
            "raw.job.export.duration",
            "http.requests",
            "http.latency",
            "db.query.time",
            "hist.service.latency",
            "blocked.noise",
            "datadog.agent.up",
            "cache.hits",
        ];
        let ctxs = make_contexts(2_000, &names, 8);
        let batches = make_mixed_batches(&ctxs, 30_000, 500, true);
        let mapper_profiles = vec![
            DogStatsDMapperProfile {
                name: "jobs".to_string(),
                prefix: "raw.job.".to_string(),
                mappings: vec![
                    DogStatsDMetricMapping {
                        metric_match: "raw.job.*.duration".to_string(),
                        match_type: "wildcard".to_string(),
                        name: "mapped.job.duration".to_string(),
                        tags: HashMap::from([("job".to_string(), "$1".to_string())]),
                    },
                    DogStatsDMetricMapping {
                        metric_match: "raw.job.*.errors".to_string(),
                        match_type: "wildcard".to_string(),
                        name: "mapped.job.errors".to_string(),
                        tags: HashMap::from([("job".to_string(), "$1".to_string())]),
                    },
                ],
            },
            DogStatsDMapperProfile {
                name: "http".to_string(),
                prefix: "http.".to_string(),
                mappings: vec![DogStatsDMetricMapping {
                    metric_match: "http.v1.*.requests".to_string(),
                    match_type: "wildcard".to_string(),
                    name: "http.requests".to_string(),
                    tags: HashMap::from([("endpoint".to_string(), "$1".to_string())]),
                }],
            },
            DogStatsDMapperProfile {
                name: "regex_profile".to_string(),
                prefix: "db.".to_string(),
                mappings: vec![DogStatsDMetricMapping {
                    metric_match: r"db\.shard_([0-9]+)\.query".to_string(),
                    match_type: "regex".to_string(),
                    name: "db.shard.query".to_string(),
                    tags: HashMap::from([("shard".to_string(), "$1".to_string())]),
                }],
            },
        ];
        let filter = MetricNameFilter {
            values: vec![
                "svc.blocked.noise".to_string(),
                "svc.debug.a".to_string(),
                "svc.debug.b".to_string(),
                "svc.debug.c".to_string(),
            ],
            match_prefix: false,
            prefix_rules: vec![MetricPrefixRule {
                prefix: "svc.hist.".to_string(),
                except_exact: vec!["svc.hist.service.latency.avg".to_string()],
                except_prefix: vec![],
            }],
        };
        let tag_entries = vec![
            MetricTagFilterEntry {
                metric_name: "svc.http.requests".to_string(),
                action: FilterAction::Exclude,
                tags: vec!["ephemeral".to_string()],
            },
            MetricTagFilterEntry {
                metric_name: "svc.mapped.job.duration".to_string(),
                action: FilterAction::Exclude,
                tags: vec!["ephemeral".to_string(), "dim5".to_string()],
            },
        ];
        let tag_values = vec![MetricTagValueAllowlistEntry {
            metric_prefix: "svc.http.".to_string(),
            tag_name: "status".to_string(),
            values: vec!["200".to_string(), "201".to_string()],
            on_miss: TagValueMismatchAction::Replace,
            replacement: "other".to_string(),
        }];
        let plan = build_production_plan(
            mapper_profiles,
            "svc",
            filter,
            true,
            tag_entries,
            tag_values,
            true,
            vec!["svc.http.requests".to_string(), "svc.mapped.job.duration".to_string()],
            true,
            vec!["svc.http.requests".to_string()],
            true,
        );
        let bindings = RuntimeBindings::default()
            .with_host_tags("host_tags", host_tags_binding())
            .with_mirroring_signal(
                "mrf",
                MetricMirroring {
                    enabled: true,
                    allowlist: vec!["svc.http.requests".to_string()],
                },
            );
        let res = run_multi_window_scenario("heavy_transform_steady", &plan, bindings, "dogstatsd", &batches, 3, 5);
        print_res(&res);
    }

    // 4. high_cardinality_churn: 100,000 unique contexts, 200,000 metrics (cache-hostile L3/DRAM pressure!).
    {
        let names = [
            "http.requests",
            "http.latency",
            "db.query.time",
            "cache.hits",
            "queue.depth",
            "rpc.calls",
        ];
        let ctxs = make_contexts(100_000, &names, 8);
        let batches = make_mixed_batches(&ctxs, 200_000, 1_000, true);
        let filter = MetricNameFilter {
            values: vec!["blocked.noise".to_string(), "legacy.metric".to_string()],
            match_prefix: false,
            prefix_rules: vec![],
        };
        let plan = build_production_plan(
            vec![],
            "",
            filter,
            true,
            vec![],
            vec![],
            true,
            vec!["http.requests".to_string()],
            true,
            vec!["queue.depth".to_string()],
            true,
        );
        let bindings = RuntimeBindings::default().with_host_tags("host_tags", host_tags_binding());
        let res = run_scenario("high_cardinality_churn", &plan, bindings, "dogstatsd", &batches, 1, 3);
        print_res(&res);
    }

    // 5. flush_heavy_fanout: 50,000 retained contexts flushed with host tags + 4 fanout branches.
    {
        let names = [
            "http.requests",
            "http.latency",
            "db.query.time",
            "cache.hits",
            "queue.depth",
            "rpc.calls",
            "worker.busy",
            "mem.rss",
        ];
        let ctxs = make_contexts(50_000, &names, 8);
        let batches = make_mixed_batches(&ctxs, 50_000, 1_000, false);
        let plan = build_production_plan(
            vec![],
            "",
            MetricNameFilter::default(),
            false,
            vec![],
            vec![],
            true,
            vec!["http.requests".to_string()],
            true,
            vec!["worker.busy".to_string()],
            false,
        );
        let bindings = RuntimeBindings::default().with_host_tags("host_tags", host_tags_binding());
        let res = run_scenario("flush_heavy_fanout", &plan, bindings, "dogstatsd", &batches, 1, 3);
        print_res(&res);
    }

    // 6. passthrough_otlp_routing: 50,000 metrics straight through OTLP -> Merge -> HostTags -> Tee -> 4 outputs.
    {
        let names = [
            "otel.http.server.duration",
            "otel.http.client.duration",
            "otel.db.client.calls",
            "otel.runtime.cpu",
            "otel.runtime.mem",
            "otel.rpc.duration",
            "otel.queue.size",
            "otel.errors",
        ];
        let ctxs = make_contexts(2_000, &names, 8);
        let batches = make_mixed_batches(&ctxs, 50_000, 500, false);
        let plan = build_production_plan(
            vec![],
            "",
            MetricNameFilter::default(),
            false,
            vec![],
            vec![],
            true,
            vec!["otel.errors".to_string()],
            true,
            vec!["otel.runtime.cpu".to_string()],
            true,
        );
        let bindings = RuntimeBindings::default().with_host_tags("host_tags", host_tags_binding());
        let res = run_scenario("passthrough_otlp_routing", &plan, bindings, "otlp", &batches, 1, 5);
        print_res(&res);
    }

    // 7. chained_two_aggregate: 10s -> 60s roll-up across 6 windows of 10k metrics (1,000 contexts).
    {
        let names = ["temp", "cpu.user", "cpu.sys", "mem.used", "disk.io"];
        let ctxs = make_contexts(1_000, &names, 6);
        let batches = make_mixed_batches(&ctxs, 10_000, 500, false);
        let plan = MetricPlan::builder()
            .node(
                "src",
                Op::Source {
                    stream: "dogstatsd".to_string(),
                },
            )
            .node(
                "agg10",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(10).unwrap(),
                    context_limit: 50_000,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node(
                "agg60",
                Op::Aggregate {
                    window_duration_secs: NonZeroU64::new(60).unwrap(),
                    context_limit: 50_000,
                    counter_expiry_secs: 0,
                    flush_open_windows: true,
                    histogram: HistogramConfiguration::default(),
                },
            )
            .node(
                "out",
                Op::Emit {
                    target: "rollup".to_string(),
                },
            )
            .edge("src", "agg10")
            .edge("agg10", "agg60")
            .edge("agg60", "out")
            .build();
        let res = run_multi_window_scenario(
            "chained_two_aggregate",
            &plan,
            RuntimeBindings::default(),
            "dogstatsd",
            &batches,
            6,
            5,
        );
        print_res(&res);
    }
}
