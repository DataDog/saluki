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
    v3::MetricData,
    MetricPayload, MetricType,
};
use foldspace_core::{
    proto::stateful::{
        batch_status::Status as BatchState, metric_datum::Data, stateful_intake_client::StatefulIntakeClient,
        BatchStatus, MetricDatum, MetricDatumSequence, MetricNameDefine, MetricResourceDefine,
        MetricResourceStringDefine, MetricSeriesBatch, MetricTagStringDefine, MetricTagsetDefine, StatefulBatch,
    },
    BatchCompressor, BatchEncodeError, LogicalMetricBatch, LogicalMetricSeries, MetricClientEffect, MetricOrigin,
    MetricPoint, MetricResource, MetricSeriesType, MetricTagSet, MetricTags, NoopBatchCompressor,
    StatefulMetricsClient, StreamId, ZstdBatchCompressor,
};
use prost::Message as _;
use protobuf::Message as _;
use stele::{Metric, MetricValue};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{transport::Channel, Request, Streaming};

use super::{
    decode::{Encoding, StreamDecoder},
    STATEFUL_STREAM_PATH,
};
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

    // The name is long and repeats, so that Zstandard really compresses the batch. A tiny batch is stored in a raw
    // block, and protobuf skips the frame header as fields that it does not know, so reading it as if it were not
    // compressed would work, and this test would not tell the default from none.
    let name = format!("by.default.{}", "x".repeat(2000));
    session.send(vec![gauge(&name, &[], &[(1, 1.0)])]).await;

    assert_eq!(intake.dump(), vec![metric(&name, &[], vec![(1, gauge_value(1.0))])]);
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

// ---------------------------------------------------------------------------------------------------------------------
// Batches that are not valid. A real client never makes these, so they are built by hand.
// ---------------------------------------------------------------------------------------------------------------------

fn datum(data: Data) -> MetricDatum {
    MetricDatum { data: Some(data) }
}

fn define_name(id: u64, value: &str) -> MetricDatum {
    datum(Data::MetricNameDefine(MetricNameDefine {
        id,
        value: value.to_string(),
    }))
}

fn define_tag(id: u64, value: &str) -> MetricDatum {
    datum(Data::MetricTagStringDefine(MetricTagStringDefine {
        id,
        value: value.to_string(),
    }))
}

fn define_tagset(id: u64, prefix_id: u64, tag_string_ids: &[u64]) -> MetricDatum {
    datum(Data::MetricTagsetDefine(MetricTagsetDefine {
        id,
        prefix_id,
        tag_string_ids: tag_string_ids.to_vec(),
    }))
}

fn define_resource_string(id: u64, value: &str) -> MetricDatum {
    datum(Data::MetricResourceStringDefine(MetricResourceStringDefine {
        id,
        value: value.to_string(),
    }))
}

/// The columns of one gauge series with one point, as the intake reads them. `change` lets a test break them.
fn gauge_columns(name_ref: i64, tagset_ref: i64, timestamp: i64, value: f64) -> MetricData {
    let mut columns = MetricData::new();
    columns.types = vec![3 | 0x30];
    columns.nameRefs = vec![name_ref];
    columns.tagsetRefs = vec![tagset_ref];
    columns.resourcesRefs = vec![0];
    columns.intervals = vec![0];
    columns.numPoints = vec![1];
    columns.sourceTypeNameRefs = vec![0];
    columns.originInfoRefs = vec![0];
    columns.timestamps = vec![timestamp];
    columns.valsFloat64 = vec![value];
    columns
}

fn series_batch(columns: &MetricData) -> MetricDatum {
    datum(Data::MetricSeriesBatch(MetricSeriesBatch {
        metric_data: columns.write_to_bytes().unwrap(),
    }))
}

/// A batch that is not compressed, so that a decoder can be given it directly.
fn plain(batch_id: u32, datums: Vec<MetricDatum>) -> StatefulBatch {
    StatefulBatch {
        batch_id,
        data: MetricDatumSequence { data: datums }.encode_to_vec(),
    }
}

/// A batch that is Zstandard compressed, as a stream that sends the default encoding sends it.
fn zstd_batch(batch_id: u32, datums: Vec<MetricDatum>) -> StatefulBatch {
    StatefulBatch {
        batch_id,
        data: zstd::stream::encode_all(plain(batch_id, datums).data.as_slice(), 3).unwrap(),
    }
}

/// A stream that is opened by hand, with the headers that a test gives it.
struct Raw {
    batches: Option<mpsc::Sender<StatefulBatch>>,
    acks: Streaming<BatchStatus>,
}

impl Raw {
    async fn open(intake: &Intake, headers: &[(&'static str, &str)]) -> Self {
        let (batches, receiver) = mpsc::channel(16);
        let mut request = Request::new(ReceiverStream::new(receiver));
        for (name, value) in headers {
            request.metadata_mut().insert(*name, value.parse().unwrap());
        }
        let acks = StatefulIntakeClient::new(intake.channel().await)
            .stateful_stream(request)
            .await
            .unwrap()
            .into_inner();
        Self {
            batches: Some(batches),
            acks,
        }
    }

    async fn zstd(intake: &Intake) -> Self {
        Self::open(intake, &[("dd-content-encoding", "zstd")]).await
    }

    async fn send(&self, batch: StatefulBatch) {
        // The stream may already have ended, which is what some of the tests are about.
        let _ = self.batches.as_ref().unwrap().send(batch).await;
    }

    /// What the stream gives next: an acknowledgement, the end of the stream, or the status that ended it.
    async fn next(&mut self) -> Result<Option<BatchStatus>, tonic::Status> {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.acks.message())
            .await
            .expect("the stream gave neither an acknowledgement nor an end")
    }

    async fn ack(&mut self) -> u32 {
        self.next().await.unwrap().expect("the stream ended").batch_id
    }

    /// Sends the batch and returns the status that ends the stream, which the batch has to cause.
    async fn refused(&mut self, batch: StatefulBatch) -> tonic::Status {
        self.send(batch).await;
        self.next().await.expect_err("the batch should have ended the stream")
    }
}

/// Reads one plain batch with a decoder of its own, and returns what went wrong.
fn error_of(decoder: &mut StreamDecoder, datums: Vec<MetricDatum>) -> String {
    decoder
        .decode_batch(&plain(1, datums).data, Encoding::Identity)
        .expect_err("the batch should not be valid")
        .to_string()
}

#[test]
fn refuses_each_way_that_a_batch_can_be_invalid() {
    let columns = || gauge_columns(1, 1, 100, 1.0);
    let defined = || vec![define_name(1, "name"), define_tag(1, "a:b"), define_tagset(1, 0, &[1])];
    let with_series = |change: &dyn Fn(&mut MetricData)| {
        let mut columns = columns();
        change(&mut columns);
        let mut datums = defined();
        datums.push(series_batch(&columns));
        datums
    };

    let cases: Vec<(&str, Vec<MetricDatum>, &str)> = vec![
        ("an empty datum", vec![MetricDatum { data: None }], "does not know"),
        ("a definition of id 0", vec![define_name(0, "x")], "id 0"),
        ("a tag of id 0", vec![define_tag(0, "x")], "id 0"),
        (
            "a tagset that names a tag that was never defined",
            vec![define_tagset(1, 0, &[9])],
            "The tag string 9 was never defined",
        ),
        (
            "a tagset whose prefix was never defined",
            vec![define_tag(1, "a:b"), define_tagset(2, 7, &[1])],
            "The tagset 7 was never defined",
        ),
        (
            "a tagset that is its own prefix",
            vec![define_tag(1, "a:b"), define_tagset(2, 2, &[1])],
            "names itself as its prefix",
        ),
        (
            "a resource set that does not pair its types with names",
            vec![
                define_resource_string(1, "host"),
                datum(Data::MetricResourceDefine(MetricResourceDefine {
                    id: 1,
                    type_string_ids: vec![1, 1],
                    name_string_ids: vec![1],
                })),
            ],
            "go in pairs",
        ),
        (
            "a resource set that names a string that was never defined",
            vec![datum(Data::MetricResourceDefine(MetricResourceDefine {
                id: 1,
                type_string_ids: vec![4],
                name_string_ids: vec![5],
            }))],
            "was never defined",
        ),
        (
            "a series whose name was never defined",
            vec![series_batch(&gauge_columns(5, 0, 100, 1.0))],
            "The name 5 was never defined",
        ),
        (
            "a series whose tagset was never defined",
            vec![define_name(1, "name"), series_batch(&gauge_columns(1, 3, 100, 1.0))],
            "The tagset 3 was never defined",
        ),
        (
            "a series whose resource set was never defined",
            with_series(&|c| c.resourcesRefs = vec![2]),
            "The resource set 2 was never defined",
        ),
        (
            "a series whose source type was never defined",
            with_series(&|c| c.sourceTypeNameRefs = vec![4]),
            "The source type 4 was never defined",
        ),
        (
            "a series whose origin was never defined",
            with_series(&|c| c.originInfoRefs = vec![6]),
            "The origin 6 was never defined",
        ),
        (
            "a series that has a unit that was never defined",
            with_series(&|c| {
                c.types = vec![3 | 0x30 | 0x200];
                c.unitRefs = vec![8];
            }),
            "The unit 8 was never defined",
        ),
        (
            "a reference that is negative",
            with_series(&|c| c.nameRefs = vec![-1]),
            "negative",
        ),
        (
            "a column that has fewer entries than there are series",
            with_series(&|c| c.nameRefs = vec![]),
            "The column nameRefs has 0 entries, and the batch has 1 series",
        ),
        (
            "a column that has more entries than there are series",
            with_series(&|c| c.intervals = vec![0, 0]),
            "The column intervals has 2 entries",
        ),
        (
            "a unit column that does not match the series that have a unit",
            with_series(&|c| c.unitRefs = vec![1]),
            "The column unitRefs has 1 entries",
        ),
        (
            "timestamps that do not match the points",
            with_series(&|c| c.timestamps = vec![1, 1]),
            "The column timestamps has 2 entries",
        ),
        (
            "a timestamp that is negative",
            with_series(&|c| c.timestamps = vec![-5]),
            "is negative",
        ),
        (
            "a series that is a sketch",
            with_series(&|c| c.types = vec![4 | 0x10]),
            "not a count, a rate or a gauge",
        ),
        (
            "a series of a type that does not exist",
            with_series(&|c| c.types = vec![9 | 0x30]),
            "not a count, a rate or a gauge",
        ),
        (
            "a value type that does not exist",
            with_series(&|c| c.types = vec![3 | 0x50]),
            "is not one that this protocol has",
        ),
        (
            "fewer values than the points need",
            with_series(&|c| c.valsFloat64 = vec![]),
            "fewer values",
        ),
        (
            "more values than the points use",
            with_series(&|c| c.valsFloat64 = vec![1.0, 2.0]),
            "the series use 1",
        ),
        (
            "a dictionary inside the series",
            with_series(&|c| c.dictNameStr = vec![3, b'a', b'b', b'c']),
            "dictionary of their own",
        ),
        (
            "sketch columns",
            with_series(&|c| c.sketchNumBins = vec![1]),
            "sketches",
        ),
    ];

    for (label, datums, expected) in cases {
        let mut decoder = StreamDecoder::default();
        let error = error_of(&mut decoder, datums);
        assert!(error.contains(expected), "{label}: expected '{expected}' in '{error}'");
    }
}

#[test]
fn takes_a_definition_again_only_with_the_value_it_had() {
    let mut decoder = StreamDecoder::default();
    decoder
        .decode_batch(
            &plain(1, vec![define_name(1, "name"), define_tag(1, "a:b")]).data,
            Encoding::Identity,
        )
        .unwrap();

    // The same definition again is a client that sent it twice, which says nothing new.
    decoder
        .decode_batch(
            &plain(
                2,
                vec![
                    define_name(1, "name"),
                    define_tagset(1, 0, &[1]),
                    define_tagset(1, 0, &[1]),
                ],
            )
            .data,
            Encoding::Identity,
        )
        .unwrap();

    // A different value for the same id says that the client and the intake no longer agree on what the id means.
    assert!(error_of(&mut decoder, vec![define_name(1, "other")]).contains("defined again with a different value"));
    assert!(error_of(&mut decoder, vec![define_tag(1, "c:d")]).contains("defined again with a different value"));
    assert!(error_of(&mut decoder, vec![define_tagset(1, 0, &[])]).contains("defined again with a different value"));
}

#[test]
fn refuses_a_batch_that_is_not_a_sequence_of_datums() {
    let mut decoder = StreamDecoder::default();
    let garbage = StatefulBatch {
        batch_id: 1,
        data: vec![0xff; 32],
    };

    let error = decoder
        .decode_batch(&garbage.data, Encoding::Identity)
        .unwrap_err()
        .to_string();

    assert!(error.contains("not a valid sequence of datums"), "{error}");
}

#[test]
fn names_the_encodings_that_it_knows_when_the_header_says_another() {
    assert_eq!(Encoding::from_header(None), Ok(Encoding::Zstd));
    assert_eq!(Encoding::from_header(Some(" GZIP ")), Ok(Encoding::Gzip));
    assert_eq!(Encoding::from_header(Some("identity")), Ok(Encoding::Identity));

    let error = Encoding::from_header(Some("brotli")).unwrap_err().to_string();

    assert!(
        error.contains("brotli") && error.contains("zstd, gzip and identity"),
        "{error}"
    );
}

#[tokio::test]
async fn ends_the_stream_with_invalid_argument_when_a_batch_is_not_valid() {
    let intake = Intake::start().await;
    let mut stream = Raw::zstd(&intake).await;

    stream
        .send(zstd_batch(
            1,
            vec![
                define_name(1, "good"),
                define_tag(1, "a:b"),
                define_tagset(1, 0, &[1]),
                series_batch(&gauge_columns(1, 1, 10, 1.0)),
            ],
        ))
        .await;
    assert_eq!(stream.ack().await, 1);

    // A series that names a tagset nobody defined.
    let status = stream
        .refused(zstd_batch(2, vec![series_batch(&gauge_columns(1, 9, 20, 2.0))]))
        .await;

    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(
        status.message().contains("Batch 2") && status.message().contains("tagset 9"),
        "{status}"
    );
    // What was read before the stream failed is kept, and what failed is not.
    assert_eq!(
        intake.dump(),
        vec![metric("good", &["a:b"], vec![(10, gauge_value(1.0))])]
    );
}

#[tokio::test]
async fn refuses_batches_that_are_not_what_the_header_says() {
    let intake = Intake::start().await;

    // Gzip data on a stream that says Zstandard.
    let mut stream = Raw::zstd(&intake).await;
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&plain(1, vec![define_name(1, "x")]).data).unwrap();
    let status = stream
        .refused(StatefulBatch {
            batch_id: 1,
            data: gzip.finish().unwrap(),
        })
        .await;
    assert_eq!(status.code(), tonic::Code::InvalidArgument);

    // An encoding that the protocol does not have.
    let mut stream = Raw::open(&intake, &[("dd-content-encoding", "brotli")]).await;
    let status = stream.refused(plain(1, vec![define_name(1, "x")])).await;
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("brotli"), "{status}");
}

#[tokio::test]
async fn refuses_a_batch_that_is_more_than_5_mib_once_decompressed() {
    let intake = Intake::start().await;
    let mut stream = Raw::zstd(&intake).await;

    // A few kilobytes that become 6 MiB: what a decompression bomb is. The intake has to stop reading it.
    let bomb = zstd::stream::encode_all(vec![0_u8; 6 * 1024 * 1024].as_slice(), 3).unwrap();
    assert!(bomb.len() < 1024 * 1024, "the bomb should be small: {}", bomb.len());
    let status = stream
        .refused(StatefulBatch {
            batch_id: 1,
            data: bomb,
        })
        .await;

    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("once decompressed"), "{status}");
}

#[test]
fn accepts_a_batch_at_the_limit_and_not_one_byte_over() {
    // A batch of definitions that is exactly 5 MiB once decompressed is read. Padding with a string of the right length
    // makes the sequence the size that is wanted.
    let batch_of = |size: usize| {
        let overhead = plain(1, vec![define_name(1, "")]).data.len();
        // The string's own length is part of the datum's header, so find the string that makes the total.
        let mut value_len = size - overhead;
        loop {
            let total = plain(1, vec![define_name(1, &"x".repeat(value_len))]).data.len();
            if total == size {
                break;
            }
            value_len = value_len + size - total;
        }
        StatefulBatch {
            batch_id: 1,
            data: zstd::stream::encode_all(
                plain(1, vec![define_name(1, &"x".repeat(value_len))]).data.as_slice(),
                3,
            )
            .unwrap(),
        }
    };

    // The state limit is the same 5 MiB, so a definition of this size is also refused for it. A decoder of its own, with
    // a larger state limit, shows what the batch limit alone does.
    let at_limit = batch_of(5 * 1024 * 1024);
    let mut decoder = StreamDecoder::with_limits(64 * 1024 * 1024, 5 * 1024 * 1024);
    assert!(decoder.decode_batch(&at_limit.data, Encoding::Zstd).is_ok());
    let over = batch_of(5 * 1024 * 1024 + 1);
    let error = StreamDecoder::with_limits(64 * 1024 * 1024, 5 * 1024 * 1024)
        .decode_batch(&over.data, Encoding::Zstd)
        .unwrap_err()
        .to_string();
    assert!(error.contains("once decompressed"), "{error}");
}

#[tokio::test]
async fn limits_what_a_stream_may_define_to_what_the_client_asked_for() {
    let intake = Intake::start().await;
    let mut stream = Raw::open(
        &intake,
        &[("dd-content-encoding", "zstd"), ("dd-state-request-bytes", "400")],
    )
    .await;

    stream.send(zstd_batch(1, vec![define_name(1, &"a".repeat(100))])).await;
    assert_eq!(stream.ack().await, 1);
    stream.send(zstd_batch(2, vec![define_name(2, &"b".repeat(100))])).await;
    assert_eq!(stream.ack().await, 2);
    let status = stream
        .refused(zstd_batch(3, vec![define_name(3, &"c".repeat(100))]))
        .await;

    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("more than the 400 bytes"), "{status}");
}

#[tokio::test]
async fn never_lets_a_stream_define_more_than_the_protocol_allows_whatever_the_client_asks_for() {
    let intake = Intake::start().await;
    // A client that asks for 10 GiB gets 5 MiB.
    let mut stream = Raw::open(
        &intake,
        &[
            ("dd-content-encoding", "zstd"),
            ("dd-state-request-bytes", "10737418240"),
        ],
    )
    .await;

    // Two batches of 3 MiB of definitions: each is under the limit of a batch, and together they are over the limit of
    // the stream.
    let big = |first_id: u64| {
        (first_id..first_id + 3)
            .map(|id| define_name(id, &"x".repeat(1024 * 1024 - 64)))
            .collect::<Vec<_>>()
    };
    stream.send(zstd_batch(1, big(1))).await;
    assert_eq!(stream.ack().await, 1);
    let status = stream.refused(zstd_batch(2, big(10))).await;

    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("more than the 5242880 bytes"), "{status}");
}

#[tokio::test]
async fn ends_the_stream_when_a_batch_id_does_not_come_after_the_one_before() {
    let intake = Intake::start().await;

    for ids in [[2_u32, 2], [5, 3], [1, 0]] {
        let mut stream = Raw::zstd(&intake).await;
        stream.send(zstd_batch(ids[0], vec![define_name(1, "name")])).await;
        assert_eq!(stream.ack().await, ids[0]);

        let status = stream.refused(zstd_batch(ids[1], vec![define_name(2, "other")])).await;

        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{ids:?}");
        assert!(status.message().contains("does not come after"), "{ids:?}: {status}");
    }
}

#[tokio::test]
async fn takes_ids_that_skip_ahead_because_a_client_may_use_ids_for_things_it_does_not_send() {
    let intake = Intake::start().await;
    let mut stream = Raw::zstd(&intake).await;

    for id in [1_u32, 4, 100] {
        stream
            .send(zstd_batch(id, vec![define_name(u64::from(id), "name")]))
            .await;
        assert_eq!(stream.ack().await, id);
    }
}

#[tokio::test]
async fn reads_a_snapshot_batch_0_and_the_batches_that_depend_on_it() {
    let intake = Intake::start().await;
    let mut stream = Raw::zstd(&intake).await;

    // A client that opens a new stream sends what it had defined first, as batch 0, and then what it has to send.
    stream
        .send(zstd_batch(
            0,
            vec![
                define_name(1, "snapshot.name"),
                define_tag(1, "env:prod"),
                define_resource_string(1, "host"),
                define_resource_string(2, "web-1"),
                datum(Data::MetricResourceDefine(MetricResourceDefine {
                    id: 1,
                    type_string_ids: vec![1],
                    name_string_ids: vec![2],
                })),
                define_tagset(1, 0, &[1]),
            ],
        ))
        .await;
    assert_eq!(stream.ack().await, 0, "the snapshot is acknowledged like any batch");

    let mut columns = gauge_columns(1, 1, 500, 4.0);
    columns.resourcesRefs = vec![1];
    stream.send(zstd_batch(1, vec![series_batch(&columns)])).await;
    assert_eq!(stream.ack().await, 1);

    assert_eq!(
        intake.dump(),
        vec![metric(
            "snapshot.name",
            &["env:prod", "host:web-1"],
            vec![(500, gauge_value(4.0))]
        )]
    );
}

#[tokio::test]
async fn refuses_a_snapshot_batch_0_that_has_series() {
    let intake = Intake::start().await;
    let mut stream = Raw::zstd(&intake).await;

    let status = stream
        .refused(zstd_batch(
            0,
            vec![define_name(1, "name"), series_batch(&gauge_columns(1, 0, 1, 1.0))],
        ))
        .await;

    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().contains("snapshot"), "{status}");
    assert!(intake.dump().is_empty(), "a series of a refused batch is not kept");
}

#[tokio::test]
async fn acknowledges_a_batch_of_definitions_with_no_series() {
    let intake = Intake::start().await;
    let mut stream = Raw::zstd(&intake).await;

    stream.send(zstd_batch(1, vec![define_name(1, "name")])).await;

    assert_eq!(stream.ack().await, 1);
    assert!(intake.dump().is_empty());
    assert!(
        intake.metrics.dump_requests().is_empty(),
        "a batch with no series is not a request that carried metrics"
    );
}

#[tokio::test]
async fn keeps_the_metrics_where_the_http_routes_serve_them() {
    use axum::{body::Body, http::StatusCode};
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    use crate::app::{initialize_app_router, DogStatsDForwardingState};

    let intake = Intake::start().await;
    // The router is the one that the intake serves, given the store that the protocol writes to.
    let router = initialize_app_router(DogStatsDForwardingState::new(), intake.metrics.clone());
    let mut session = open_zstd(&intake).await;
    session.send(vec![gauge("over.http", &["a:b"], &[(5, 1.5)])]).await;

    let get = |path: &'static str| {
        let router = router.clone();
        async move {
            let response = router
                .oneshot(http::Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.into_body().collect().await.unwrap().to_bytes()
        }
    };

    let dump: Vec<Metric> = serde_json::from_slice(&get("/metrics/dump").await).unwrap();
    assert_eq!(dump, vec![metric("over.http", &["a:b"], vec![(5, gauge_value(1.5))])]);

    let requests: serde_json::Value = serde_json::from_slice(&get("/metrics/dump_requests").await).unwrap();
    assert_eq!(requests[0]["path"], STATEFUL_STREAM_PATH);
    assert_eq!(requests[0]["headers"]["dd-api-key"], "<redacted>");
    assert_eq!(requests[0]["items"][0]["context"]["name"], "over.http");
}

#[tokio::test]
async fn refuses_a_call_to_the_method_when_the_protocol_is_not_turned_on() {
    // A case that does not name the protocol gets an answer at once that says so, and not a stream that hangs.
    let metrics = MetricsState::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(listener, GrpcIntakeState::new()));
    let intake = Intake { addr, metrics };

    let (_keep_open, receiver) = mpsc::channel::<StatefulBatch>(1);
    let status = StatefulIntakeClient::new(intake.channel().await)
        .stateful_stream(Request::new(ReceiverStream::new(receiver)))
        .await
        .expect_err("the call should be refused");

    assert_eq!(status.code(), tonic::Code::Unimplemented);
    assert!(status.message().contains("methods"), "{status}");
}
