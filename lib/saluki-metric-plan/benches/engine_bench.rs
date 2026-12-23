//! Criterion micro/macro benchmarks for `FusedMetricEngine`.

use std::{collections::HashMap, hint::black_box, num::NonZeroU64};

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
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

fn make_contexts(count: usize, names: &[&str]) -> Vec<Context> {
    let envs = ["prod", "staging", "dev", "canary"];
    let services = ["checkout", "payments", "auth", "search"];
    let statuses = ["200", "201", "400", "500"];
    (0..count)
        .map(|i| {
            let mut tags = TagSet::with_capacity(6);
            tags.insert_tag(format!("env:{}", envs[i % envs.len()]).as_str());
            tags.insert_tag(format!("service:{}", services[(i / 4) % services.len()]).as_str());
            tags.insert_tag(format!("status:{}", statuses[(i / 3) % statuses.len()]).as_str());
            tags.insert_tag(format!("ephemeral:{}", i % 17).as_str());
            tags.insert_tag(format!("pod:pod-{}", i % 64).as_str());
            tags.insert_tag(format!("az:us-east-1{}", (b'a' + (i % 3) as u8) as char).as_str());
            Context::from_parts(names[i % names.len()].to_string(), tags)
        })
        .collect()
}

fn make_batch(contexts: &[Context], count: usize) -> Vec<Metric> {
    (0..count)
        .map(|i| {
            let ctx = contexts[i % contexts.len()].clone();
            match i % 10 {
                0..=4 => Metric::counter(ctx, 1.0),
                5..=7 => Metric::gauge(ctx, (i % 100) as f64),
                8 => Metric::histogram(ctx, ((i % 200) + 1) as f64),
                _ => Metric::distribution(ctx, ((i % 200) + 1) as f64),
            }
        })
        .collect()
}

fn bench_heavy_ingest_and_flush(c: &mut Criterion) {
    let names = [
        "raw.job.billing.duration",
        "raw.job.ingest.duration",
        "http.requests",
        "http.latency",
        "hist.service.latency",
        "blocked.noise",
        "datadog.agent.up",
        "cache.hits",
    ];
    let contexts = make_contexts(1_000, &names);
    let batch = make_batch(&contexts, 5_000);

    let plan = MetricPlan::builder()
        .node("src", Op::Source { stream: "dsd".into() })
        .node(
            "map",
            Op::Map {
                profiles: vec![DogStatsDMapperProfile {
                    name: "jobs".into(),
                    prefix: "raw.job.".into(),
                    mappings: vec![DogStatsDMetricMapping {
                        metric_match: "raw.job.*.duration".into(),
                        match_type: "wildcard".into(),
                        name: "mapped.job.duration".into(),
                        tags: HashMap::from([("job".into(), "$1".into())]),
                    }],
                }],
            },
        )
        .node(
            "pf",
            Op::PrefixFilter {
                metric_prefix: "svc".into(),
                metric_prefix_blocklist: vec!["datadog.".into()],
                filter: MetricNameFilter {
                    values: vec!["svc.blocked.noise".into()],
                    match_prefix: false,
                    prefix_rules: vec![MetricPrefixRule {
                        prefix: "svc.hist.".into(),
                        except_exact: vec!["svc.hist.service.latency.avg".into()],
                        except_prefix: vec![],
                    }],
                },
            },
        )
        .node("split", Op::TimestampSplit)
        .node(
            "tf",
            Op::TagFilter {
                entries: vec![MetricTagFilterEntry {
                    metric_name: "svc.http.requests".into(),
                    action: FilterAction::Exclude,
                    tags: vec!["ephemeral".into()],
                }],
                value_allowlists: vec![MetricTagValueAllowlistEntry {
                    metric_prefix: "svc.http.".into(),
                    tag_name: "status".into(),
                    values: vec!["200".into(), "201".into()],
                    on_miss: TagValueMismatchAction::Replace,
                    replacement: "other".into(),
                }],
            },
        )
        .node(
            "agg",
            Op::Aggregate {
                window_duration_secs: NonZeroU64::new(10).unwrap(),
                context_limit: 50_000,
                counter_expiry_secs: 300,
                flush_open_windows: true,
                histogram: HistogramConfiguration::default(),
            },
        )
        .node("rejoin", Op::Merge)
        .node(
            "post",
            Op::HistogramSuffixFilter {
                filter: MetricNameFilter {
                    values: vec!["svc.blocked.noise".into()],
                    match_prefix: false,
                    prefix_rules: vec![MetricPrefixRule {
                        prefix: "svc.hist.".into(),
                        except_exact: vec!["svc.hist.service.latency.avg".into()],
                        except_prefix: vec![],
                    }],
                },
                histogram_aggregates: vec!["max".into(), "median".into(), "avg".into(), "count".into()],
                histogram_percentiles: vec!["0.95".into()],
            },
        )
        .node("ht", Op::EnrichHostTags { binding: "ht".into() })
        .node("tee", Op::Tee)
        .node(
            "p_out",
            Op::Emit {
                target: "primary".into(),
            },
        )
        .node(
            "r_flt",
            Op::RouteFilter {
                kind: RouteFilterKind::Allowlist {
                    names: vec!["svc.http.requests".into()],
                    prefixes: vec![],
                },
            },
        )
        .node(
            "r_out",
            Op::Emit {
                target: "routing_0".into(),
            },
        )
        .node(
            "m_flt",
            Op::RouteFilter {
                kind: RouteFilterKind::Mirroring {
                    enabled: true,
                    policy: MetricMirroring {
                        enabled: false,
                        allowlist: vec![],
                    },
                    signal_binding: Some("mrf".into()),
                },
            },
        )
        .node("m_out", Op::Emit { target: "mrf".into() })
        .edge("src", "map")
        .edge("map", "pf")
        .edge("pf", "split")
        .edge_port("split", SPLIT_UNTIMESTAMPED_PORT, "tf")
        .edge("tf", "agg")
        .edge("agg", "rejoin")
        .edge_port("split", SPLIT_TIMESTAMPED_PORT, "rejoin")
        .edge("rejoin", "post")
        .edge("post", "ht")
        .edge("ht", "tee")
        .edge("tee", "p_out")
        .edge("tee", "r_flt")
        .edge("r_flt", "r_out")
        .edge("tee", "m_flt")
        .edge("m_flt", "m_out")
        .build();

    let validated = validate_plan(&plan).unwrap();
    let bindings = RuntimeBindings::default().with_host_tags(
        "ht",
        SharedTagSet::from_iter([
            Tag::from("host:node-1"),
            Tag::from("region:us-east-1"),
            Tag::from("cluster:prod"),
        ]),
    );
    let mut engine = FusedMetricEngine::compile(&validated, bindings).unwrap();
    let s_idx = engine.stream_index("dsd").unwrap();
    let mut tick = 1_700_000_012u64;

    let mut group = c.benchmark_group("FusedMetricEngine");
    group.throughput(Throughput::Elements(batch.len() as u64));
    group.bench_function("heavy_5k_ingest_and_flush", |b| {
        b.iter_batched(
            || batch.clone(),
            |input| {
                let mut count = 0usize;
                engine.ingest(s_idx, tick, input, |t, m| {
                    count += 1;
                    black_box((t, m));
                });
                tick += 10;
                engine.flush(tick, false, |t, m| {
                    count += 1;
                    black_box((t, m));
                });
                black_box(count)
            },
            BatchSize::LargeInput,
        );
    });
    group.finish();
}

criterion_group!(benches, bench_heavy_ingest_and_flush);
criterion_main!(benches);
