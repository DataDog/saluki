//! Tests of the stateful metrics protocol, which is what a stream of batches is acknowledged with, and the seam where a
//! decoder reads them.
//!
//! The batches here are envelopes that are built by hand: an id, and bytes that mean nothing, because this module never
//! reads what is in a batch. The decoder is a fake that is told what each batch holds, by the bytes that it has, and
//! returns the metrics that it is told. What these tests check is everything that is on this side of the seam: that a
//! stream is acknowledged in order, that each call has its own decoder, and that what a decoder returns is kept where
//! `/metrics/dump` shows it as it shows the metrics of an HTTP request. A decoder that reads what the Foldspace client
//! writes is tested where it is written, with that client, which is not here.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{body::Body, http::StatusCode, Router};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use http_body_util::BodyExt as _;
use prost::Message as _;
use stele::{Metric, MetricValue};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{client::Grpc, transport::Channel, Request, Streaming};
use tonic_prost::ProstCodec;
use tower::ServiceExt as _;

use super::{
    proto::{batch_status::Status as BatchState, BatchStatus},
    BatchDecoder, DecodeError, DecoderFactory, StatefulBatch, StatefulMetrics, STATEFUL_STREAM_PATH,
};
use crate::{
    app::{initialize_app_router, DogStatsDForwardingState, MetricsState},
    grpc::{
        build_dump_router,
        method::Headers,
        protocols::{register, Stores},
        serve, GrpcIntakeState,
    },
};

// ---------------------------------------------------------------------------------------------------------------------
// The intake, and a sender of batches.
// ---------------------------------------------------------------------------------------------------------------------

/// The intake, listening on a free port, with the protocol turned on.
struct Intake {
    addr: SocketAddr,
    metrics: MetricsState,
    grpc: GrpcIntakeState,
}

impl Intake {
    /// The protocol as a case turns it on, by its name, which registers it with the decoder that reads nothing.
    async fn by_name() -> Self {
        let metrics = MetricsState::new();
        let state = register(
            GrpcIntakeState::new(),
            &["stateful_metrics".to_string()],
            &Stores {
                metrics: metrics.clone(),
            },
        )
        .expect("the protocol is known");
        Self::serving(state, metrics).await
    }

    /// The protocol with the decoders that a test gives it.
    async fn with(decoders: DecoderFactory) -> Self {
        let metrics = MetricsState::new();
        let state = GrpcIntakeState::new().with_method(StatefulMetrics::new(metrics.clone(), decoders));
        Self::serving(state, metrics).await
    }

    async fn serving(grpc: GrpcIntakeState, metrics: MetricsState) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, grpc.clone()));
        Self { addr, metrics, grpc }
    }

    async fn channel(&self) -> Channel {
        Channel::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect()
            .await
            .unwrap()
    }

    /// The routes that the intake serves over HTTP, which keep metrics in the store that the protocol writes to.
    fn router(&self) -> Router {
        initialize_app_router(DogStatsDForwardingState::new(), self.metrics.clone())
    }

    /// The route that dumps what the gRPC listener saw.
    fn grpc_router(&self) -> Router {
        build_dump_router(self.grpc.clone())
    }
}

/// Reads a JSON answer of a route.
async fn get(router: &Router, path: &str) -> serde_json::Value {
    let response = router
        .clone()
        .oneshot(http::Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

/// What the intake holds, as `/metrics/dump` answers it.
async fn dump(router: &Router) -> Vec<Metric> {
    serde_json::from_value(get(router, "/metrics/dump").await).unwrap()
}

/// A batch whose bytes mean nothing: the protocol does not read them.
fn batch(batch_id: u32, data: &[u8]) -> StatefulBatch {
    StatefulBatch {
        batch_id,
        data: data.to_vec(),
    }
}

/// One call to the method, with the batches that a test sends and the acknowledgements that it gets back.
struct Stream {
    batches: Option<mpsc::Sender<StatefulBatch>>,
    acks: Streaming<BatchStatus>,
}

impl Stream {
    /// Opens a call with the given headers. It is open when this returns, whether or not a batch was sent.
    async fn open(intake: &Intake, headers: &[(&'static str, &str)]) -> Self {
        let (batches, receiver) = mpsc::channel(16);
        let mut request = Request::new(ReceiverStream::new(receiver));
        for (name, value) in headers {
            request.metadata_mut().insert(*name, value.parse().unwrap());
        }

        let mut client = Grpc::new(intake.channel().await);
        client.ready().await.unwrap();
        let acks = client
            .streaming(
                request,
                http::uri::PathAndQuery::from_static(STATEFUL_STREAM_PATH),
                ProstCodec::<StatefulBatch, BatchStatus>::default(),
            )
            .await
            .unwrap()
            .into_inner();
        Self {
            batches: Some(batches),
            acks,
        }
    }

    /// Opens a call as Agent Data Plane's stateful transport does, with its three headers.
    async fn adp(intake: &Intake) -> Self {
        Self::open(
            intake,
            &[
                ("dd-api-key", "secret-api-key"),
                ("dd-content-encoding", "zstd"),
                ("dd-state-request-bytes", "5242880"),
            ],
        )
        .await
    }

    async fn send(&self, batch: StatefulBatch) {
        // The stream may already have ended, which is what some of the tests are about.
        let _ = self.batches.as_ref().unwrap().send(batch).await;
    }

    /// What the stream gives next: an acknowledgement, the end of the stream, or the status that ended it.
    async fn next(&mut self) -> Result<Option<BatchStatus>, tonic::Status> {
        tokio::time::timeout(Duration::from_secs(5), self.acks.message())
            .await
            .expect("the stream gave neither an acknowledgement nor an end")
    }

    /// Sends the batch, and returns the id that it is acknowledged with, which has to say that it was received.
    async fn send_and_ack(&mut self, batch: StatefulBatch) -> u32 {
        self.send(batch).await;
        let ack = self.next().await.unwrap().expect("the stream ended");
        assert_eq!(ack.status, BatchState::Ok as i32);
        ack.batch_id
    }

    /// Sends the batch, and returns the status that ends the stream, which the batch has to cause.
    async fn refused(&mut self, batch: StatefulBatch) -> tonic::Status {
        self.send(batch).await;
        self.next().await.expect_err("the batch should have ended the stream")
    }

    /// Closes the sending side, as a client does when it is done, and returns how the stream ended.
    async fn close(mut self) -> Option<tonic::Status> {
        self.batches = None;
        match self.next().await {
            Ok(None) => None,
            Ok(Some(ack)) => panic!("unexpected acknowledgement of batch {}", ack.batch_id),
            Err(status) => Some(status),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// A decoder that reads nothing, and says what it is told.
// ---------------------------------------------------------------------------------------------------------------------

/// The bytes of a batch that the fake decoder refuses to read.
const REFUSED: &[u8] = b"refuse";

/// What the factory saw: the headers of each call that it made a decoder for, and each batch that a decoder was given,
/// as the number of its call and its id.
#[derive(Clone, Default)]
struct Calls {
    headers: Arc<Mutex<Vec<Headers>>>,
    decoded: Arc<Mutex<Vec<(usize, u32)>>>,
}

impl Calls {
    fn headers(&self) -> Vec<Headers> {
        self.headers.lock().unwrap().clone()
    }

    fn decoded(&self) -> Vec<(usize, u32)> {
        self.decoded.lock().unwrap().clone()
    }
}

/// Gives back the metrics that it is told a batch holds, which it finds by the bytes of the batch, and refuses
/// [`REFUSED`].
struct Fake {
    call: usize,
    canned: Arc<HashMap<Vec<u8>, Vec<Metric>>>,
    calls: Calls,
}

impl BatchDecoder for Fake {
    fn decode_batch(&mut self, batch: &StatefulBatch) -> Result<Vec<Metric>, DecodeError> {
        self.calls.decoded.lock().unwrap().push((self.call, batch.batch_id));
        if batch.data == REFUSED {
            return Err(DecodeError::new("the fake decoder does not read these bytes"));
        }
        Ok(self.canned.get(&batch.data).cloned().unwrap_or_default())
    }
}

/// A factory of fake decoders, which give back `canned` for the batches that have the bytes it names, and what it saw.
fn fake_decoders(canned: Vec<(&[u8], Vec<Metric>)>) -> (DecoderFactory, Calls) {
    let canned: Arc<HashMap<_, _>> = Arc::new(
        canned
            .into_iter()
            .map(|(data, metrics)| (data.to_vec(), metrics))
            .collect(),
    );
    let calls = Calls::default();

    let seen = calls.clone();
    let factory: DecoderFactory = Arc::new(move |headers: &Headers| {
        let mut all = seen.headers.lock().unwrap();
        all.push(headers.clone());
        Box::new(Fake {
            call: all.len() - 1,
            canned: canned.clone(),
            calls: seen.clone(),
        })
    });
    (factory, calls)
}

fn gauge(name: &str, tags: &[&str], timestamp: u64, value: f64) -> Metric {
    Metric::new(
        name,
        tags.iter().map(ToString::to_string).collect(),
        vec![(timestamp, MetricValue::Gauge { value })],
    )
}

/// The same metric with its tags in order. The order of the tags of a metric is not part of what it is, and a
/// comparison of two intakes does not look at it.
fn with_sorted_tags(metric: Metric) -> Metric {
    let values = metric.values().to_vec();
    let (name, mut tags) = metric.context().clone().into_parts();
    tags.sort();
    Metric::new(name, tags, values)
}

// ---------------------------------------------------------------------------------------------------------------------
// Acknowledgements, and the order of a stream.
// ---------------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn acknowledges_each_batch_with_its_id_in_the_order_that_they_were_sent() {
    let intake = Intake::by_name().await;
    let mut stream = Stream::adp(&intake).await;

    for id in [0, 1, 2, 5, 6] {
        assert_eq!(stream.send_and_ack(batch(id, b"placeholder")).await, id);
    }

    // A client that is done closes its side, and the stream ends well.
    assert!(stream.close().await.is_none());
}

#[tokio::test]
async fn acknowledges_a_batch_whatever_its_bytes_hold() {
    let intake = Intake::by_name().await;
    let mut stream = Stream::adp(&intake).await;

    // The protocol reads the id and nothing else, so an empty batch, bytes that are not compressed, and a large one are
    // acknowledged alike.
    let payloads: [Vec<u8>; 3] = [Vec::new(), vec![0xff; 64], vec![0; 2 * 1024 * 1024]];
    for (id, data) in (1..).zip(&payloads) {
        assert_eq!(stream.send_and_ack(batch(id, data)).await, id);
    }
}

#[tokio::test]
async fn opens_a_call_with_batch_0_or_with_any_other_id() {
    let intake = Intake::by_name().await;

    // Batch 0 is a snapshot that a new stream may start with, and a stream that has no snapshot starts at 1.
    let mut snapshot = Stream::adp(&intake).await;
    assert_eq!(snapshot.send_and_ack(batch(0, b"snapshot")).await, 0);
    assert_eq!(snapshot.send_and_ack(batch(1, b"data")).await, 1);

    let mut without = Stream::adp(&intake).await;
    assert_eq!(without.send_and_ack(batch(1, b"data")).await, 1);

    // What a call has to be is increasing, and not to begin at a particular number.
    let mut late = Stream::adp(&intake).await;
    assert_eq!(late.send_and_ack(batch(7, b"data")).await, 7);
    assert_eq!(late.send_and_ack(batch(8, b"data")).await, 8);
}

#[tokio::test]
async fn refuses_an_id_that_does_not_come_after_the_one_before_and_says_why() {
    let intake = Intake::by_name().await;

    // (the ids that are sent, the batch that is refused, the batch it should have come after)
    for (sent, refused, after) in [
        (vec![3], 3, 3),
        (vec![1, 2, 3], 2, 3),
        (vec![5], 2, 5),
        (vec![1], 0, 1),
        (vec![u32::MAX], u32::MAX, u32::MAX),
    ] {
        let mut stream = Stream::adp(&intake).await;
        for id in &sent {
            assert_eq!(stream.send_and_ack(batch(*id, b"data")).await, *id);
        }

        let status = stream.refused(batch(refused, b"data")).await;

        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{sent:?} then {refused}");
        let message = status.message();
        assert!(
            message.contains(&format!("Batch {refused} does not come after batch {after}")),
            "{message}"
        );
        assert!(message.contains("the ids of a stream increase"), "{message}");
    }
}

#[tokio::test]
async fn keeps_the_ids_of_two_streams_apart() {
    let (decoders, calls) = fake_decoders(Vec::new());
    let intake = Intake::with(decoders).await;
    let mut first = Stream::adp(&intake).await;
    let mut second = Stream::adp(&intake).await;

    // Each stream numbers its batches from the start, so the same ids arrive on both.
    for id in [1, 2, 3] {
        assert_eq!(first.send_and_ack(batch(id, b"data")).await, id);
    }
    for id in [1, 2] {
        assert_eq!(second.send_and_ack(batch(id, b"data")).await, id);
    }

    // One stream that repeats an id ends, and the other goes on.
    let status = first.refused(batch(2, b"data")).await;
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert_eq!(second.send_and_ack(batch(3, b"data")).await, 3);

    // Each stream has a decoder of its own, and a batch that was refused for its id never reached a decoder.
    assert_eq!(calls.decoded(), [(0, 1), (0, 2), (0, 3), (1, 1), (1, 2), (1, 3)]);
}

// ---------------------------------------------------------------------------------------------------------------------
// The seam: the decoder that a call has, and what it gives back.
// ---------------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn makes_one_decoder_for_each_call_when_it_opens_with_the_headers_of_the_call() {
    let (decoders, calls) = fake_decoders(Vec::new());
    let intake = Intake::with(decoders).await;

    // The decoder is made when the call opens, before a batch has been sent.
    let mut gzip = Stream::open(
        &intake,
        &[
            ("dd-api-key", "secret-api-key"),
            ("dd-content-encoding", "gzip"),
            ("dd-state-request-bytes", "1048576"),
        ],
    )
    .await;
    assert_eq!(calls.headers().len(), 1);

    // More batches on the same call do not make more decoders.
    for id in [1, 2, 3] {
        gzip.send_and_ack(batch(id, b"data")).await;
    }
    assert_eq!(calls.headers().len(), 1);

    // A call with other headers makes one with those.
    let _bare = Stream::open(&intake, &[]).await;
    let headers = calls.headers();
    assert_eq!(headers.len(), 2);

    // The two headers that say how to read a call arrive as the client sent them, and the credentials do not.
    assert_eq!(headers[0]["dd-content-encoding"], "gzip");
    assert_eq!(headers[0]["dd-state-request-bytes"], "1048576");
    assert_eq!(headers[0]["dd-api-key"], "<redacted>");
    assert!(!format!("{headers:?}").contains("secret-api-key"));
    assert!(!headers[1].contains_key("dd-content-encoding"));
    assert!(!headers[1].contains_key("dd-state-request-bytes"));
}

#[tokio::test]
async fn keeps_what_a_decoder_returns_in_the_dump_as_the_http_routes_keep_what_they_receive() {
    use datadog_protos::metrics::{
        metric_payload::{MetricPoint, MetricSeries, Resource},
        MetricPayload, MetricType,
    };
    use protobuf::Message as _;

    // The series as an HTTP sender writes it: its host is a resource.
    let mut series = MetricSeries::new();
    series.set_metric("web.requests".into());
    series.set_type(MetricType::GAUGE);
    series.tags = vec!["env:prod".into(), "service:api".into()];
    let mut host = Resource::new();
    host.set_type("host".into());
    host.set_name("web-1".into());
    series.resources.push(host);
    let mut point = MetricPoint::new();
    point.timestamp = 1_700_000_000;
    point.value = 2.5;
    series.points.push(point);
    let mut payload = MetricPayload::new();
    payload.series.push(series);

    // The same series as a decoder gives it: the host is among the tags.
    let decoded = gauge(
        "web.requests",
        &["service:api", "host:web-1", "env:prod"],
        1_700_000_000,
        2.5,
    );
    let (decoders, _) = fake_decoders(vec![(b"web", vec![decoded])]);
    let intake = Intake::with(decoders).await;
    let router = intake.router();

    let response = router
        .clone()
        .oneshot(
            http::Request::post("/api/v2/series")
                .header("user-agent", "test-sender/1.2.3")
                .body(Body::from(payload.write_to_bytes().unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let mut stream = Stream::adp(&intake).await;
    stream.send_and_ack(batch(1, b"web")).await;

    // The dump holds the metric of each, and they are the same metric.
    let held = dump(&router).await;
    assert_eq!(held.len(), 2);
    let (over_http, over_grpc) = (with_sorted_tags(held[0].clone()), with_sorted_tags(held[1].clone()));
    assert_eq!(over_http.context().name(), "web.requests");
    assert_eq!(over_http, over_grpc);
    assert_eq!(
        serde_json::to_value(&over_http).unwrap(),
        serde_json::to_value(&over_grpc).unwrap()
    );
}

#[tokio::test]
async fn lists_each_batch_that_held_metrics_as_a_request_to_the_method() {
    let (decoders, _) = fake_decoders(vec![
        (b"first", vec![gauge("first", &["env:prod"], 100, 1.0)]),
        (b"third", vec![gauge("third", &[], 300, 3.0)]),
    ]);
    let intake = Intake::with(decoders).await;
    let router = intake.router();
    let mut stream = Stream::adp(&intake).await;

    // The second batch holds no metrics, so it is not a request that carried any.
    stream.send_and_ack(batch(1, b"first")).await;
    stream.send_and_ack(batch(2, b"nothing")).await;
    stream.send_and_ack(batch(3, b"third")).await;

    let requests = get(&router, "/metrics/dump_requests").await;
    let requests = requests.as_array().unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request["path"], STATEFUL_STREAM_PATH);
        assert_eq!(request["headers"]["dd-content-encoding"], "zstd");
        assert_eq!(request["headers"]["dd-state-request-bytes"], "5242880");
        // The credentials of the call are not kept.
        assert_eq!(request["headers"]["dd-api-key"], "<redacted>");
    }
    assert_eq!(requests[0]["items"][0]["context"]["name"], "first");
    assert_eq!(requests[1]["items"][0]["context"]["name"], "third");

    // And what the dump shows is what the requests carried, in the order that the batches came.
    let names: Vec<_> = dump(&router)
        .await
        .iter()
        .map(|m| m.context().name().to_string())
        .collect();
    assert_eq!(names, ["first", "third"]);
}

#[tokio::test]
async fn ends_the_call_when_the_decoder_refuses_a_batch_and_keeps_what_the_batches_before_it_gave() {
    let (decoders, calls) = fake_decoders(vec![(b"first", vec![gauge("first", &[], 100, 1.0)])]);
    let intake = Intake::with(decoders).await;
    let router = intake.router();
    let mut stream = Stream::adp(&intake).await;

    stream.send_and_ack(batch(1, b"first")).await;
    let status = stream.refused(batch(2, REFUSED)).await;

    // The call ends with `INVALID_ARGUMENT`, and says which batch, and what the decoder said.
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status.message().starts_with("Batch 2: "), "{}", status.message());
    assert!(
        status.message().contains("the fake decoder does not read these bytes"),
        "{}",
        status.message()
    );
    // What the call read before is still in the dump.
    assert_eq!(dump(&router).await.len(), 1);
    assert_eq!(dump(&router).await[0].context().name(), "first");
    assert_eq!(calls.decoded(), [(0, 1), (0, 2)]);

    // Only that call ended: the client opens another one, and it is read.
    let mut again = Stream::adp(&intake).await;
    assert_eq!(again.send_and_ack(batch(1, b"first")).await, 1);
    assert_eq!(dump(&router).await.len(), 2);
}

#[tokio::test]
async fn acknowledges_and_keeps_nothing_with_the_decoder_that_it_is_registered_with() {
    let intake = Intake::by_name().await;
    let router = intake.router();
    let mut stream = Stream::adp(&intake).await;

    for id in [0, 1, 2] {
        assert_eq!(stream.send_and_ack(batch(id, b"placeholder")).await, id);
    }

    assert!(dump(&router).await.is_empty());
    assert!(intake.metrics.dump_requests().is_empty());
    assert_eq!(get(&router, "/metrics/dump_requests").await, serde_json::json!([]));
}

// ---------------------------------------------------------------------------------------------------------------------
// What the listener keeps of the stream, whatever decoder there is.
// ---------------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn keeps_the_batches_of_the_stream_as_they_were_sent_in_the_dump_of_the_grpc_listener() {
    let intake = Intake::by_name().await;
    let mut stream = Stream::adp(&intake).await;
    stream.send_and_ack(batch(0, b"snapshot")).await;
    stream.send_and_ack(batch(1, b"data")).await;

    let calls = get(&intake.grpc_router(), "/grpc/dump_requests").await;
    let calls = calls.as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["path"], STATEFUL_STREAM_PATH);
    assert_eq!(calls[0]["headers"]["dd-api-key"], "<redacted>");
    assert_eq!(calls[0]["headers"]["dd-content-encoding"], "zstd");

    let kept: Vec<StatefulBatch> = calls[0]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| StatefulBatch::decode(STANDARD.decode(message.as_str().unwrap()).unwrap().as_slice()).unwrap())
        .collect();
    assert_eq!(kept, [batch(0, b"snapshot"), batch(1, b"data")]);
}
