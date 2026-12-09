//! Tests of the stateful metrics protocol.
//!
//! The payloads here are made by the client that Agent Data Plane uses, which is `StatefulMetricsClient` of
//! `foldspace-core`, and they travel over a real gRPC connection to the real listener, with the headers that Agent Data
//! Plane sets. So what is checked is that this intake reads what that client writes, and not that the decoder agrees with
//! a test that was written by the same hand.

use std::{
    io::{Read as _, Write as _},
    net::SocketAddr,
    time::Instant,
};

use datadog_protos::metrics::{
    metric_payload::{MetricPoint as ProtoPoint, MetricSeries, Resource},
    MetricPayload, MetricType,
};
use foldspace_core::{
    proto::stateful::{
        batch_status::Status as BatchState, metric_datum::Data, stateful_intake_client::StatefulIntakeClient,
        BatchStatus, MetricDatumSequence, StatefulBatch,
    },
    BatchCompressor, BatchEncodeError, LogicalMetricBatch, LogicalMetricSeries, MetricClientEffect, MetricOrigin,
    MetricPoint, MetricResource, MetricSeriesType, MetricTagSet, MetricTags, NoopBatchCompressor,
    StatefulMetricsClient, StreamId, ZstdBatchCompressor,
};
use prost::Message as _;
use stele::{Metric, MetricValue};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{transport::Channel, Request, Streaming};

use super::{decode::StreamDecoder, STATEFUL_STREAM_PATH};
use crate::{
    app::MetricsState,
    grpc::{
        protocols::{register, Stores},
        serve, GrpcIntakeState,
    },
};

/// The intake, listening on a free port, with the protocol turned on the way a case turns it on: by its name.
struct Intake {
    addr: SocketAddr,
    metrics: MetricsState,
}

impl Intake {
    async fn start() -> Self {
        let metrics = MetricsState::new();
        let state = register(
            GrpcIntakeState::new(),
            &["stateful_metrics".to_string()],
            &Stores {
                metrics: metrics.clone(),
            },
        )
        .expect("the protocol is known");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, state));
        Self { addr, metrics }
    }

    async fn channel(&self) -> Channel {
        Channel::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect()
            .await
            .unwrap()
    }

    /// What the intake holds, as `/metrics/dump` answers it, with the tags of each metric in order. The order of the
    /// tags of a metric is not part of what it is, and a comparison of two intakes does not look at it.
    fn dump(&self) -> Vec<Metric> {
        self.metrics.dump_metrics().into_iter().map(with_sorted_tags).collect()
    }
}

/// A client of the protocol, as Agent Data Plane runs one: it opens a stream with the headers that ADP sets, sends the
/// payloads that the Foldspace client makes, waits for the acknowledgement of each while the stream stays open, and
/// reports each to the client.
struct Session<C: BatchCompressor> {
    client: StatefulMetricsClient<C>,
    stream_id: StreamId,
    batches: Option<mpsc::Sender<StatefulBatch>>,
    acks: Streaming<BatchStatus>,
}

impl<C: BatchCompressor> Session<C> {
    /// Opens a stream. `encoding` is what the `dd-content-encoding` header says, and `None` leaves the header out.
    async fn open(intake: &Intake, compressor: C, encoding: Option<&str>) -> Self {
        let mut client = StatefulMetricsClient::new(Default::default(), compressor);
        let stream_id = match client.start().as_slice() {
            [MetricClientEffect::OpenStream { stream_id, .. }] => *stream_id,
            effects => panic!("the client should open one stream, and it did {effects:?}"),
        };
        assert!(client.handle_stream_opened(stream_id).is_empty());

        let (batches, receiver) = mpsc::channel(16);
        let mut request = Request::new(ReceiverStream::new(receiver));
        let metadata = request.metadata_mut();
        metadata.insert("dd-api-key", "test-key".parse().unwrap());
        metadata.insert("dd-state-request-bytes", "5242880".parse().unwrap());
        if let Some(encoding) = encoding {
            metadata.insert("dd-content-encoding", encoding.parse().unwrap());
        }
        let acks = StatefulIntakeClient::new(intake.channel().await)
            .stateful_stream(request)
            .await
            .expect("the stream opens before the client has sent anything")
            .into_inner();

        Self {
            client,
            stream_id,
            batches: Some(batches),
            acks,
        }
    }

    /// Sends the series as one batch, and returns the payloads that the client made for them.
    async fn send(&mut self, series: Vec<LogicalMetricSeries>) -> Vec<StatefulBatch> {
        let batch = LogicalMetricBatch::new(series);
        let mut effects = self.client.push_batch(batch, Instant::now()).unwrap();
        effects.extend(self.client.flush(Instant::now()).unwrap());

        let payloads: Vec<StatefulBatch> = effects
            .into_iter()
            .filter_map(|effect| match effect {
                MetricClientEffect::SendPayload { payload, .. } => Some(payload),
                _ => None,
            })
            .collect();
        for payload in &payloads {
            self.send_payload(payload.clone()).await;
            let ack = self.ack().await;
            assert_eq!(ack.batch_id, payload.batch_id, "the acknowledgements come in order");
            self.client.handle_ack(self.stream_id, u64::from(ack.batch_id));
        }
        payloads
    }

    async fn send_payload(&self, payload: StatefulBatch) {
        self.batches.as_ref().unwrap().send(payload).await.unwrap();
    }

    /// Waits for the next acknowledgement, which has to come while the stream is still open.
    async fn ack(&mut self) -> BatchStatus {
        let ack = tokio::time::timeout(std::time::Duration::from_secs(5), self.acks.message())
            .await
            .expect("no acknowledgement came while the stream was open")
            .expect("the stream failed")
            .expect("the stream ended");
        assert_eq!(ack.status, BatchState::Ok as i32);
        ack
    }

    /// Closes the stream from the client's side, and returns how it ended.
    async fn close(mut self) -> Option<tonic::Status> {
        self.batches = None;
        loop {
            match self.acks.message().await {
                Ok(Some(_)) => {}
                Ok(None) => return None,
                Err(status) => return Some(status),
            }
        }
    }
}

/// Opens a Zstandard stream, which is the one that Agent Data Plane opens.
async fn open_zstd(intake: &Intake) -> Session<ZstdBatchCompressor> {
    Session::open(intake, ZstdBatchCompressor::new(3), Some("zstd")).await
}

/// A compressor that the Foldspace client does not have, to send gzip.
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

fn metric(name: &str, tag_list: &[&str], values: Vec<(u64, MetricValue)>) -> Metric {
    Metric::new(name, tags(tag_list), values)
}

fn gauge_value(value: f64) -> MetricValue {
    MetricValue::Gauge { value }
}

/// The datums of a payload, which is compressed with Zstandard.
fn datums(payload: &StatefulBatch) -> Vec<Data> {
    let bytes = zstd::stream::decode_all(payload.data.as_slice()).unwrap();
    MetricDatumSequence::decode(bytes.as_slice())
        .unwrap()
        .data
        .into_iter()
        .filter_map(|datum| datum.data)
        .collect()
}

#[tokio::test]
async fn reads_count_rate_and_gauge_series_of_a_real_client() {
    let intake = Intake::start().await;
    let mut session = open_zstd(&intake).await;

    session
        .send(vec![
            series(
                "app.requests",
                MetricSeriesType::Count,
                &["env:prod", "service:api"],
                &[(1_700_000_000, 5.0), (1_700_000_010, 7.0)],
            ),
            series(
                "app.rate",
                MetricSeriesType::Rate,
                &["env:prod"],
                &[(1_700_000_000, 0.5)],
            )
            .with_interval(10),
            gauge("app.temperature", &[], &[(1_700_000_000, -3.25)]),
        ])
        .await;

    assert_eq!(
        intake.dump(),
        vec![
            metric(
                "app.requests",
                &["env:prod", "service:api"],
                vec![
                    (1_700_000_000, MetricValue::Count { value: 5.0 }),
                    (1_700_000_010, MetricValue::Count { value: 7.0 }),
                ],
            ),
            metric(
                "app.rate",
                &["env:prod"],
                vec![(
                    1_700_000_000,
                    MetricValue::Rate {
                        interval: 10,
                        value: 0.5
                    }
                )],
            ),
            metric("app.temperature", &[], vec![(1_700_000_000, gauge_value(-3.25))]),
        ]
    );
    assert!(session.close().await.is_none(), "the stream ends well");
}

#[tokio::test]
async fn reads_every_kind_of_value_that_the_client_writes() {
    let intake = Intake::start().await;
    let mut session = open_zstd(&intake).await;

    // The client picks the narrowest encoding that holds a series: zero, a small integer, a large integer, a value that
    // fits in 32 bits, and one that needs 64.
    let values = [
        ("zero", 0.0),
        ("small_integer", -42.0),
        ("large_integer", 1_234_567_890_123.0),
        ("float32", 0.5),
        ("float64", 0.1),
    ];
    session
        .send(
            values
                .iter()
                .map(|(name, value)| gauge(&format!("value.{name}"), &[], &[(1_700_000_000, *value)]))
                .collect(),
        )
        .await;

    let expected: Vec<Metric> = values
        .iter()
        .map(|(name, value)| {
            metric(
                &format!("value.{name}"),
                &[],
                vec![(1_700_000_000, gauge_value(*value))],
            )
        })
        .collect();
    assert_eq!(intake.dump(), expected);
}

#[tokio::test]
async fn gives_the_host_as_a_tag_and_accepts_the_rest_of_a_series_metadata() {
    let intake = Intake::start().await;
    let mut session = open_zstd(&intake).await;

    session
        .send(vec![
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
        ])
        .await;

    // The host is a tag, as it is in what the HTTP routes keep. The device, the unit, the source type and the origin are
    // not part of what a metric is here, but the series that carries them has to be read.
    assert_eq!(
        intake.dump(),
        vec![
            metric(
                "with.metadata",
                &["env:prod", "host:web-1"],
                vec![(1_700_000_000, gauge_value(1.0))],
            ),
            metric("hostless", &[], vec![(1_700_000_000, gauge_value(2.0))]),
        ]
    );
}

#[tokio::test]
async fn reads_a_tagset_that_builds_on_a_prefix() {
    let intake = Intake::start().await;
    let mut session = open_zstd(&intake).await;

    let mut prefixed = gauge("prefixed", &[], &[(1_700_000_000, 1.0)]);
    prefixed.set_tags(MetricTagSet {
        prefix: MetricTags::from(tags(&["env:prod", "region:us"])),
        values: MetricTags::from(tags(&["pod:a"])),
    });
    let payloads = session.send(vec![prefixed]).await;

    // This is only a test of prefixes if the client really made one.
    let has_prefix = datums(&payloads[0])
        .iter()
        .any(|datum| matches!(datum, Data::MetricTagsetDefine(define) if define.prefix_id != 0));
    assert!(has_prefix, "the client should have defined a tagset with a prefix");

    assert_eq!(
        intake.dump(),
        vec![metric(
            "prefixed",
            &["env:prod", "pod:a", "region:us"],
            vec![(1_700_000_000, gauge_value(1.0))],
        )]
    );
}

#[tokio::test]
async fn reuses_what_a_stream_defined_in_the_batches_after_it() {
    let intake = Intake::start().await;
    let mut session = open_zstd(&intake).await;
    let tag_list = ["env:prod", "service:api", "region:us"];

    let first = session
        .send(vec![gauge("reused", &tag_list, &[(1_700_000_000, 1.0)])])
        .await;
    let second = session
        .send(vec![gauge("reused", &tag_list, &[(1_700_000_010, 2.0)])])
        .await;
    let third = session
        .send(vec![gauge("reused", &tag_list, &[(1_700_000_020, 3.0)])])
        .await;

    // The later batches say nothing about the name and the tags, so reading them depends on the first.
    let definitions = |payloads: &[StatefulBatch]| {
        datums(&payloads[0])
            .iter()
            .filter(|datum| !matches!(datum, Data::MetricSeriesBatch(_)))
            .count()
    };
    assert!(definitions(&first) > 0);
    assert_eq!(definitions(&second), 0);
    assert_eq!(definitions(&third), 0);
    assert_eq!(
        [first[0].batch_id, second[0].batch_id, third[0].batch_id],
        [1, 2, 3],
        "the batches of a stream are numbered in order"
    );

    assert_eq!(
        intake.dump(),
        (1..=3)
            .map(|i| metric(
                "reused",
                &["env:prod", "region:us", "service:api"],
                vec![(1_700_000_000 + (i - 1) * 10, gauge_value(i as f64))]
            ))
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn keeps_the_definitions_of_two_streams_apart() {
    let intake = Intake::start().await;
    let mut one = open_zstd(&intake).await;
    let mut other = open_zstd(&intake).await;

    // Each client numbers its own definitions from the start, so both define the name 1 and the tag 1, as different
    // strings. A decoder that shared them between streams would give one stream the other's names.
    one.send(vec![gauge("from.one", &["stream:one"], &[(1, 1.0)])]).await;
    other
        .send(vec![gauge("from.other", &["stream:other"], &[(2, 2.0)])])
        .await;
    one.send(vec![gauge("from.one", &["stream:one"], &[(3, 3.0)])]).await;
    other
        .send(vec![gauge("from.other", &["stream:other"], &[(4, 4.0)])])
        .await;

    let dump = intake.dump();
    let of = |name: &str| -> Vec<Metric> { dump.iter().filter(|m| m.context().name() == name).cloned().collect() };
    assert_eq!(
        of("from.one"),
        vec![
            metric("from.one", &["stream:one"], vec![(1, gauge_value(1.0))]),
            metric("from.one", &["stream:one"], vec![(3, gauge_value(3.0))]),
        ]
    );
    assert_eq!(
        of("from.other"),
        vec![
            metric("from.other", &["stream:other"], vec![(2, gauge_value(2.0))]),
            metric("from.other", &["stream:other"], vec![(4, gauge_value(4.0))]),
        ]
    );
    assert_eq!(dump.len(), 4);
}

#[tokio::test]
async fn reads_what_the_http_routes_would_make_of_the_same_series() {
    // The oracle is the reader of the V2 payload, which is written by someone else: if both agree, the series of a
    // stateful stream and the series of an HTTP request come out the same.
    let mut payload = MetricPayload::new();
    let mut proto_series = MetricSeries::new();
    proto_series.set_metric("oracle.requests".into());
    proto_series.set_type(MetricType::RATE);
    proto_series.interval = 10;
    proto_series.tags = vec!["env:prod".into(), "service:api".into()];
    let mut host = Resource::new();
    host.set_type("host".into());
    host.set_name("web-1".into());
    proto_series.resources.push(host);
    let mut point = ProtoPoint::new();
    point.timestamp = 1_700_000_000;
    point.value = 0.75;
    proto_series.points.push(point);
    payload.series.push(proto_series);
    let mut expected = Metric::try_from_series_v2(payload).unwrap();

    let intake = Intake::start().await;
    let mut session = open_zstd(&intake).await;
    session
        .send(vec![series(
            "oracle.requests",
            MetricSeriesType::Rate,
            &["env:prod", "service:api"],
            &[(1_700_000_000, 0.75)],
        )
        .with_interval(10)
        .with_resources(vec![MetricResource::new("host", "web-1")])])
        .await;

    let actual = intake.dump();
    assert_eq!(actual.len(), 1);
    assert_eq!(expected.len(), 1);
    assert_eq!(actual[0], with_sorted_tags(expected.remove(0)));
}

fn with_sorted_tags(metric: Metric) -> Metric {
    let values = metric.values().to_vec();
    let (name, mut tags) = metric.context().clone().into_parts();
    tags.sort();
    Metric::new(name, tags, values)
}

#[tokio::test]
async fn records_each_batch_that_carried_series_as_a_request_to_the_method() {
    let intake = Intake::start().await;
    let mut session = open_zstd(&intake).await;

    session.send(vec![gauge("first", &[], &[(1, 1.0)])]).await;
    session.send(vec![gauge("second", &[], &[(2, 2.0)])]).await;

    let requests = intake.metrics.dump_requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.path(), STATEFUL_STREAM_PATH);
        assert_eq!(request.header("dd-content-encoding"), Some("zstd"));
        assert_eq!(request.header("dd-state-request-bytes"), Some("5242880"));
        // The credentials of the call are not kept.
        assert_eq!(request.header("dd-api-key"), Some("<redacted>"));
    }
    let names: Vec<_> = requests
        .iter()
        .map(|request| request.items()[0].context().name().to_string())
        .collect();
    assert_eq!(names, ["first", "second"]);
}

#[tokio::test]
async fn reads_batches_that_are_compressed_with_gzip_or_not_at_all() {
    let intake = Intake::start().await;

    let mut gzip = Session::open(&intake, Gzip, Some("gzip")).await;
    gzip.send(vec![gauge("via.gzip", &["a:b"], &[(1, 1.0)])]).await;

    let mut identity = Session::open(&intake, NoopBatchCompressor, Some("identity")).await;
    identity.send(vec![gauge("via.identity", &["c:d"], &[(2, 2.0)])]).await;

    assert_eq!(
        intake.dump(),
        vec![
            metric("via.gzip", &["a:b"], vec![(1, gauge_value(1.0))]),
            metric("via.identity", &["c:d"], vec![(2, gauge_value(2.0))]),
        ]
    );
}

#[tokio::test]
async fn reads_zstd_when_the_call_names_no_encoding() {
    let intake = Intake::start().await;
    let mut session = Session::open(&intake, ZstdBatchCompressor::new(3), None).await;

    session.send(vec![gauge("by.default", &[], &[(1, 1.0)])]).await;

    assert_eq!(
        intake.dump(),
        vec![metric("by.default", &[], vec![(1, gauge_value(1.0))])]
    );
}

#[test]
fn a_decoder_reads_the_batch_of_a_real_client_on_its_own() {
    // The same batch, without a connection: it shows that the decoder is what reads it, and not the plumbing.
    let mut client = StatefulMetricsClient::new(Default::default(), NoopBatchCompressor);
    let stream_id = match client.start().as_slice() {
        [MetricClientEffect::OpenStream { stream_id, .. }] => *stream_id,
        effects => panic!("{effects:?}"),
    };
    client.handle_stream_opened(stream_id);
    let mut effects = client
        .push_batch(
            LogicalMetricBatch::new(vec![gauge("alone", &["k:v"], &[(7, 1.5)])]),
            Instant::now(),
        )
        .unwrap();
    effects.extend(client.flush(Instant::now()).unwrap());
    let payload = effects
        .into_iter()
        .find_map(|effect| match effect {
            MetricClientEffect::SendPayload { payload, .. } => Some(payload),
            _ => None,
        })
        .unwrap();

    let batch = StreamDecoder::default()
        .decode_batch(&payload.data, super::decode::Encoding::Identity)
        .unwrap();

    assert!(batch.has_series_batch);
    assert_eq!(
        batch.metrics,
        vec![metric("alone", &["k:v"], vec![(7, gauge_value(1.5))])]
    );
}
