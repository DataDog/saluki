//! Writes the fixtures of the stateful metrics protocol of the mock intake.
//!
//! A fixture is a stream that the real Foldspace client wrote: the `StatefulBatch` messages that it made for some series,
//! one after the other. Each is kept in two files next to `generator/`:
//!
//! - `<name>.batches` holds the batches, each as a protobuf message with its length in front of it, in the order that the
//!   client sent them.
//! - `<name>.json` says how to send them, and what the intake has to read from them. What it has to read is worked out
//!   here from the series that were given to the client, and never from what the intake reads.
//!
//! `cargo run` writes the files. `cargo run -- --check` writes nothing, and fails if a file is not what the client makes
//! now. The compressors are deterministic, so a client that has not changed makes the same bytes.

use std::{
    fs,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Instant,
};

use foldspace_core::{
    proto::stateful::StatefulBatch, BatchCompressor, BatchEncodeError, LogicalMetricBatch, LogicalMetricSeries,
    MetricClientEffect, MetricOrigin, MetricPoint, MetricResource, MetricSeriesType, MetricTagSet, MetricTags,
    NoopBatchCompressor, StatefulMetricsClient, ZstdBatchCompressor,
};
use prost::Message as _;
use serde::Serialize;

/// How a stream is compressed: what the client's compressor does, and what the call says in `dd-content-encoding`.
#[derive(Clone, Copy)]
enum Compression {
    Zstd,
    Gzip,
    Identity,
}

/// A stream to capture: the series that the client is given, one group for each batch that it sends.
struct Scenario {
    name: &'static str,
    description: &'static str,
    compression: Compression,
    /// What the call says in `dd-content-encoding`. `None` leaves the header out, which the protocol reads as zstd.
    header: Option<&'static str>,
    batches: Vec<Vec<LogicalMetricSeries>>,
}

/// A compressor that the Foldspace client does not have, to write gzip.
#[derive(Clone)]
struct Gzip;

impl BatchCompressor for Gzip {
    fn content_encoding(&self) -> Option<&'static str> {
        Some("gzip")
    }

    fn compress(&self, serialized: &[u8]) -> Result<Vec<u8>, BatchEncodeError> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(serialized)
            .map_err(|e| BatchEncodeError::Compress(e.to_string()))?;
        encoder.finish().map_err(|e| BatchEncodeError::Compress(e.to_string()))
    }

    fn decompress(&self, compressed: &[u8]) -> Result<Vec<u8>, BatchEncodeError> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(compressed)
            .read_to_end(&mut out)
            .map_err(|e| BatchEncodeError::Decompress(e.to_string()))?;
        Ok(out)
    }
}

fn tags(tags: &[&str]) -> Vec<String> {
    tags.iter().map(ToString::to_string).collect()
}

fn series(name: &str, kind: MetricSeriesType, tag_list: &[&str], points: &[(i64, f64)]) -> LogicalMetricSeries {
    LogicalMetricSeries::new(
        name,
        kind,
        points
            .iter()
            .map(|(timestamp, value)| MetricPoint::new(*timestamp, *value))
            .collect(),
    )
    .with_tags(MetricTagSet::standalone(tags(tag_list)))
}

fn gauge(name: &str, tag_list: &[&str], points: &[(i64, f64)]) -> LogicalMetricSeries {
    series(name, MetricSeriesType::Gauge, tag_list, points)
}

fn zstd(name: &'static str, description: &'static str, batches: Vec<Vec<LogicalMetricSeries>>) -> Scenario {
    Scenario {
        name,
        description,
        compression: Compression::Zstd,
        header: Some("zstd"),
        batches,
    }
}

fn scenarios() -> Vec<Scenario> {
    // The client picks the narrowest encoding that holds a series: zero, a small integer, a large integer, a value that
    // fits in 32 bits, and one that needs 64.
    let values = [
        ("zero", 0.0),
        ("small_integer", -42.0),
        ("large_integer", 1_234_567_890_123.0),
        ("float32", 0.5),
        ("float64", 0.1),
    ];

    let mut prefixed = gauge("prefixed", &[], &[(1_700_000_000, 1.0)]);
    prefixed.set_tags(MetricTagSet {
        prefix: MetricTags::from(tags(&["env:prod", "region:us"])),
        values: MetricTags::from(tags(&["pod:a"])),
    });

    let reused_tags = ["env:prod", "service:api", "region:us"];

    // A long name that repeats, so that zstd really compresses the batch. A tiny batch is stored in a raw block, and
    // protobuf skips the frame header as fields that it does not know, so a batch that was read as if it were not
    // compressed would still be read, and a test would not tell the default from none.
    let long_name = format!("by.default.{}", "x".repeat(2000));

    vec![
        zstd(
            "count_rate_gauge",
            "A count with two points, a rate with an interval, and a gauge with no tags.",
            vec![vec![
                series(
                    "app.requests",
                    MetricSeriesType::Count,
                    &["env:prod", "service:api"],
                    &[(1_700_000_000, 5.0), (1_700_000_010, 7.0)],
                ),
                series("app.rate", MetricSeriesType::Rate, &["env:prod"], &[(1_700_000_000, 0.5)]).with_interval(10),
                gauge("app.temperature", &[], &[(1_700_000_000, -3.25)]),
            ]],
        ),
        zstd(
            "value_kinds",
            "One gauge for each kind of value that the client writes.",
            vec![values
                .iter()
                .map(|(name, value)| gauge(&format!("value.{name}"), &[], &[(1_700_000_000, *value)]))
                .collect()],
        ),
        zstd(
            "metadata",
            "A series with a host, a device, a unit, a source type, an origin and no_index, and one with an empty host.",
            vec![vec![
                gauge("with.metadata", &["env:prod"], &[(1_700_000_000, 1.0)])
                    .with_resources(vec![
                        MetricResource::new("host", "web-1"),
                        MetricResource::new("device", "eth0"),
                    ])
                    .with_unit("request")
                    .with_source_type_name("docker".to_string())
                    .with_origin(MetricOrigin::new(10, 10, 0))
                    .with_no_index(true),
                gauge("hostless", &[], &[(1_700_000_000, 2.0)]).with_resources(vec![MetricResource::new("host", "")]),
            ]],
        ),
        zstd(
            "prefix_tagset",
            "A series whose tagset builds on a prefix tagset.",
            vec![vec![prefixed]],
        ),
        zstd(
            "reused_definitions",
            "Three batches of one stream, where the last two define nothing and use what the first defined.",
            vec![
                vec![gauge("reused", &reused_tags, &[(1_700_000_000, 1.0)])],
                vec![gauge("reused", &reused_tags, &[(1_700_000_010, 2.0)])],
                vec![gauge("reused", &reused_tags, &[(1_700_000_020, 3.0)])],
            ],
        ),
        zstd(
            "two_streams_one",
            "The first of two streams that number their definitions alike: the name 1 and the tag 1 are different strings.",
            vec![
                vec![gauge("from.one", &["stream:one"], &[(1, 1.0)])],
                vec![gauge("from.one", &["stream:one"], &[(3, 3.0)])],
            ],
        ),
        zstd(
            "two_streams_other",
            "The second of two streams that number their definitions alike.",
            vec![
                vec![gauge("from.other", &["stream:other"], &[(2, 2.0)])],
                vec![gauge("from.other", &["stream:other"], &[(4, 4.0)])],
            ],
        ),
        zstd(
            "oracle",
            "A rate with a host and an interval, which a test also reads from a V2 payload with the reader of the HTTP routes.",
            vec![vec![series(
                "oracle.requests",
                MetricSeriesType::Rate,
                &["env:prod", "service:api"],
                &[(1_700_000_000, 0.75)],
            )
            .with_interval(10)
            .with_resources(vec![MetricResource::new("host", "web-1")])]],
        ),
        zstd(
            "two_batches",
            "Two batches of one stream, with one gauge each.",
            vec![
                vec![gauge("first", &[], &[(1, 1.0)])],
                vec![gauge("second", &[], &[(2, 2.0)])],
            ],
        ),
        Scenario {
            name: "gzip",
            description: "A stream that is compressed with gzip.",
            compression: Compression::Gzip,
            header: Some("gzip"),
            batches: vec![vec![gauge("via.gzip", &["a:b"], &[(1, 1.0)])]],
        },
        Scenario {
            name: "identity",
            description: "A stream that is not compressed.",
            compression: Compression::Identity,
            header: Some("identity"),
            batches: vec![vec![gauge("via.identity", &["c:d"], &[(2, 2.0)])]],
        },
        Scenario {
            name: "default_encoding",
            description: "A stream that is compressed with zstd, on a call that names no encoding.",
            compression: Compression::Zstd,
            header: None,
            batches: vec![vec![gauge(&long_name, &[], &[(1, 1.0)])]],
        },
    ]
}

/// Gives the series to a client, one batch at a time, as Agent Data Plane does, and returns what the client sends.
fn capture<C: BatchCompressor>(compressor: C, batches: &[Vec<LogicalMetricSeries>]) -> Vec<StatefulBatch> {
    let mut client = StatefulMetricsClient::new(Default::default(), compressor);
    let stream_id = match client.start().as_slice() {
        [MetricClientEffect::OpenStream { stream_id, .. }] => *stream_id,
        effects => panic!("the client should open one stream, and it did {effects:?}"),
    };
    assert!(client.handle_stream_opened(stream_id).is_empty());

    let mut sent = Vec::new();
    for series in batches {
        let mut effects = client
            .push_batch(LogicalMetricBatch::new(series.clone()), Instant::now())
            .expect("the client takes the series");
        effects.extend(client.flush(Instant::now()).expect("the client flushes"));
        let mut payloads: Vec<StatefulBatch> = effects
            .into_iter()
            .filter_map(|effect| match effect {
                MetricClientEffect::SendPayload { payload, .. } => Some(payload),
                _ => None,
            })
            .collect();
        assert_eq!(payloads.len(), 1, "a group of series should be one batch");
        let payload = payloads.remove(0);
        // The intake acknowledges each batch before the next is sent, and so does this: the client forgets what an
        // acknowledged batch needed to be replayed with.
        client.handle_ack(stream_id, u64::from(payload.batch_id));
        sent.push(payload);
    }
    sent
}

/// What the intake has to read for one series, worked out from the series that the client was given.
#[derive(Serialize)]
struct Expected {
    name: String,
    /// Every tag, and the host as `host:<name>` when the series has one, in order.
    tags: Vec<String>,
    kind: &'static str,
    /// The interval of a rate, and 0 for the rest.
    interval: u64,
    /// The timestamp and the value of each point.
    points: Vec<(i64, f64)>,
}

fn expected(series: &LogicalMetricSeries) -> Expected {
    let mut tags: Vec<String> = series
        .tags()
        .prefix
        .iter()
        .chain(series.tags().values.iter())
        .map(ToString::to_string)
        .collect();
    // The host is a tag where the intake keeps a metric, as it is in what the HTTP routes keep.
    if let Some(host) = series
        .resources()
        .iter()
        .find(|r| r.kind == "host" && !r.name.is_empty())
    {
        tags.push(format!("host:{}", host.name));
    }
    tags.sort();
    tags.dedup();

    let (kind, interval) = match series.metric_type() {
        MetricSeriesType::Count => ("count", 0),
        MetricSeriesType::Rate => ("rate", series.interval()),
        MetricSeriesType::Gauge => ("gauge", 0),
    };
    Expected {
        name: series.name().to_string(),
        tags,
        kind,
        interval,
        points: series.points().iter().map(|p| (p.timestamp, p.value)).collect(),
    }
}

#[derive(Serialize)]
struct BatchEntry {
    batch_id: u32,
    /// How many series the client was given for this batch.
    series: usize,
}

#[derive(Serialize)]
struct Manifest {
    description: &'static str,
    /// What the call says in `dd-content-encoding`, or `null` when it names none.
    encoding: Option<&'static str>,
    batches: Vec<BatchEntry>,
    series: Vec<Expected>,
}

/// The files of one scenario, as bytes, by file name.
fn files(scenario: &Scenario) -> [(String, Vec<u8>); 2] {
    let sent = match scenario.compression {
        Compression::Zstd => capture(ZstdBatchCompressor::new(3), &scenario.batches),
        Compression::Gzip => capture(Gzip, &scenario.batches),
        Compression::Identity => capture(NoopBatchCompressor, &scenario.batches),
    };

    let mut batches = Vec::new();
    for batch in &sent {
        batches.extend(batch.encode_length_delimited_to_vec());
    }

    let manifest = Manifest {
        description: scenario.description,
        encoding: scenario.header,
        batches: sent
            .iter()
            .zip(&scenario.batches)
            .map(|(batch, series)| BatchEntry {
                batch_id: batch.batch_id,
                series: series.len(),
            })
            .collect(),
        series: scenario.batches.iter().flatten().map(expected).collect(),
    };
    let mut json = serde_json::to_vec_pretty(&manifest).expect("the manifest is JSON");
    json.push(b'\n');

    [
        (format!("{}.batches", scenario.name), batches),
        (format!("{}.json", scenario.name), json),
    ]
}

fn main() -> ExitCode {
    let check = std::env::args().skip(1).any(|argument| argument == "--check");
    let dir: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");

    let mut stale = 0;
    for scenario in scenarios() {
        for (file, bytes) in files(&scenario) {
            let path = dir.join(&file);
            if check {
                if fs::read(&path).ok().as_deref() != Some(bytes.as_slice()) {
                    eprintln!("{file}: not what the client writes now");
                    stale += 1;
                }
            } else {
                fs::write(&path, &bytes).unwrap_or_else(|e| panic!("cannot write {}: {e}", path.display()));
                println!("wrote {file} ({} bytes)", bytes.len());
            }
        }
    }

    if stale == 0 {
        ExitCode::SUCCESS
    } else {
        eprintln!("{stale} file(s) are stale: run the generator to write them again");
        ExitCode::FAILURE
    }
}
