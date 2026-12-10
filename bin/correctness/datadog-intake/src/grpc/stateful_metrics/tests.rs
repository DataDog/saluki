//! Tests of the stateful metrics protocol.
//!
//! The batches here are built by hand, so that they can be invalid in every way a batch can be. The batches that a real
//! client writes are in the fixtures.

use std::{io::Write as _, net::SocketAddr};

use datadog_protos::metrics::v3::MetricData;
use prost::Message as _;
use protobuf::Message as _;
use stele::{Metric, MetricValue};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{transport::Channel, Request, Streaming};

use super::{
    decode::{Encoding, StreamDecoder},
    proto::{
        metric_datum::Data, stateful_intake_client::StatefulIntakeClient, BatchStatus, MetricDatum,
        MetricDatumSequence, MetricNameDefine, MetricResourceDefine, MetricResourceStringDefine, MetricSeriesBatch,
        MetricTagStringDefine, MetricTagsetDefine, StatefulBatch,
    },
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

fn tags(tags: &[&str]) -> Vec<String> {
    tags.iter().map(ToString::to_string).collect()
}

fn metric(name: &str, tag_list: &[&str], values: Vec<(u64, MetricValue)>) -> Metric {
    Metric::new(name, tags(tag_list), values)
}

fn gauge_value(value: f64) -> MetricValue {
    MetricValue::Gauge { value }
}

fn with_sorted_tags(metric: Metric) -> Metric {
    let values = metric.values().to_vec();
    let (name, mut tags) = metric.context().clone().into_parts();
    tags.sort();
    Metric::new(name, tags, values)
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

/// A batch that is zstd compressed, as a stream that sends the default encoding sends it.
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

    // Gzip data on a stream that says zstd.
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
