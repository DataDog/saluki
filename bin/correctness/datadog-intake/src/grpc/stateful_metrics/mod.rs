//! The stateful metrics protocol: one call to `StatefulStream` carries batches of metrics, in order.
//!
//! The intake acknowledges each batch with its id, and ends the call with `INVALID_ARGUMENT` if an id does not
//! increase. This module reads only the envelope: the id and the opaque `data`. A [`BatchDecoder`], made for each call
//! from its headers, turns a batch into metrics, which are kept where the HTTP routes keep theirs so `/metrics/dump`
//! shows them alike. [`Decoder`] is the server decoder of the Foldspace library, so the intake reads a stream as the
//! library that wrote it does, and only turns what it returns into the metrics that the HTTP routes keep.

mod decode;

use foldspace_core::proto::stateful::{batch_status::Status as BatchState, BatchStatus, StatefulBatch};
use saluki_error::GenericError;
use stele::Metric;
use tonic::Status;

pub use self::decode::Decoder;
use super::{
    method::{Headers, Method, TypedCall},
    GrpcIntakeState,
};
use crate::app::MetricsState;

/// The path of the method that carries a stream, as it is on the wire.
pub const STATEFUL_STREAM_PATH: &str = "/datadog.intake.stateful.StatefulIntake/StatefulStream";

/// Reads the batches of one call, and returns the metrics that each holds.
///
/// A decoder lives as long as its call, so it keeps what earlier batches defined. It gets each batch once, in order,
/// with ids that increase. An error ends the call with `INVALID_ARGUMENT`, and the metrics of earlier batches stay.
pub trait BatchDecoder: Send {
    /// Reads one batch, and returns the metrics that it holds, which may be none.
    ///
    /// # Errors
    ///
    /// If the batch cannot be read, an error that says why.
    fn decode_batch(&mut self, batch: &StatefulBatch) -> Result<Vec<Metric>, GenericError>;
}

/// Turns the protocol on, with the decoder that reads what the Foldspace client writes.
pub fn register(state: GrpcIntakeState, metrics: &MetricsState) -> GrpcIntakeState {
    state.with_method(StatefulMetrics::new(metrics.clone(), |headers| {
        Box::new(Decoder::from_headers(headers))
    }))
}

/// Makes the decoder of a call from the call's headers.
type Decoders = Box<dyn Fn(&Headers) -> Box<dyn BatchDecoder> + Send + Sync>;

/// The method `StatefulStream`.
pub struct StatefulMetrics {
    metrics: MetricsState,
    decoders: Decoders,
}

impl StatefulMetrics {
    /// Makes the method. `decoders` makes the decoder of a call from the call's headers, and `metrics` keeps what the
    /// decoders return.
    pub fn new(
        metrics: MetricsState, decoders: impl Fn(&Headers) -> Box<dyn BatchDecoder> + Send + Sync + 'static,
    ) -> Self {
        Self {
            metrics,
            decoders: Box::new(decoders),
        }
    }
}

impl Method for StatefulMetrics {
    const PATH: &'static str = STATEFUL_STREAM_PATH;
    type Request = StatefulBatch;
    type Response = BatchStatus;
    type Call = StatefulStream;

    fn start(&self, headers: &Headers) -> StatefulStream {
        StatefulStream {
            metrics: self.metrics.clone(),
            headers: headers.clone(),
            decoder: (self.decoders)(headers),
            last_batch_id: None,
        }
    }
}

/// One call to `StatefulStream`: its decoder, and the id of the last batch it read.
pub struct StatefulStream {
    metrics: MetricsState,
    headers: Headers,
    decoder: Box<dyn BatchDecoder>,
    last_batch_id: Option<u32>,
}

impl TypedCall<StatefulBatch, BatchStatus> for StatefulStream {
    fn on_message(&mut self, batch: StatefulBatch) -> Result<Vec<BatchStatus>, Status> {
        // Any id may open a call, and each one after it has to be higher. That is what lets the acknowledgements, which
        // are in order too, say which batches the intake has.
        if let Some(last) = self.last_batch_id {
            if batch.batch_id <= last {
                return Err(Status::invalid_argument(format!(
                    "Batch {} does not come after batch {last}: the ids of a stream increase.",
                    batch.batch_id
                )));
            }
        }

        let metrics = self
            .decoder
            .decode_batch(&batch)
            .map_err(|error| Status::invalid_argument(format!("Batch {}: {error:#}", batch.batch_id)))?;
        self.last_batch_id = Some(batch.batch_id);

        if !metrics.is_empty() {
            self.metrics
                .merge_grpc_metrics(STATEFUL_STREAM_PATH, &self.headers, metrics);
        }
        Ok(vec![BatchStatus {
            batch_id: batch.batch_id,
            status: BatchState::Ok as i32,
        }])
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use axum::{body::Body, http::StatusCode, Router};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use http_body_util::BodyExt as _;
    use prost::Message as _;
    use saluki_error::generic_error;
    use stele::MetricValue;
    use tokio::{net::TcpListener, sync::mpsc};
    use tokio_stream::wrappers::ReceiverStream;
    use tonic::{client::Grpc, transport::Channel, Request, Streaming};
    use tonic_prost::ProstCodec;
    use tower::ServiceExt as _;

    use super::*;
    use crate::{
        app::{initialize_app_router, DogStatsDForwardingState, RequestStates},
        grpc::{build_dump_router, protocols, serve},
    };

    /// The bytes of a batch that the fake decoder refuses to read.
    const REFUSED: &[u8] = b"refuse";

    /// The intake serving on a free port, with the protocol turned on.
    struct Intake {
        addr: SocketAddr,
        states: RequestStates,
        grpc: GrpcIntakeState,
    }

    impl Intake {
        /// The protocol as a case turns it on, by name, with the decoder that reads what the Foldspace client writes.
        async fn registered() -> Self {
            let states = RequestStates::new();
            let names = ["stateful_metrics".to_string()];
            let grpc =
                protocols::register(GrpcIntakeState::new(), &names, &states.metrics).expect("the protocol is known");
            Self::start(grpc, states).await
        }

        /// The method with a fake decoder that keeps nothing, for tests of what surrounds the decoder.
        async fn acknowledging() -> Self {
            Self::with(fakes(Vec::new()).0).await
        }

        /// The method, with the decoders that a test gives it.
        async fn with(decoders: impl Fn(&Headers) -> Box<dyn BatchDecoder> + Send + Sync + 'static) -> Self {
            let states = RequestStates::new();
            let grpc = GrpcIntakeState::new().with_method(StatefulMetrics::new(states.metrics.clone(), decoders));
            Self::start(grpc, states).await
        }

        async fn start(grpc: GrpcIntakeState, states: RequestStates) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(serve(listener, grpc.clone()));
            Self { addr, states, grpc }
        }

        /// The HTTP routes, which keep metrics in the store that the protocol writes to.
        fn router(&self) -> Router {
            initialize_app_router(DogStatsDForwardingState::new(), self.states.clone())
        }
    }

    async fn get(router: &Router, path: &str) -> serde_json::Value {
        let request = http::Request::get(path).body(Body::empty()).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        serde_json::from_slice(&response.into_body().collect().await.unwrap().to_bytes()).unwrap()
    }

    /// What the intake holds, as `/metrics/dump` answers it.
    async fn dump(router: &Router) -> Vec<Metric> {
        serde_json::from_value(get(router, "/metrics/dump").await).unwrap()
    }

    /// One call to the method: the batches that a test sends, and the acknowledgements that come back.
    struct Stream {
        batches: Option<mpsc::Sender<StatefulBatch>>,
        acks: Streaming<BatchStatus>,
    }

    impl Stream {
        /// Opens a call with the given headers. It is open when this returns, before any batch is sent.
        async fn open(intake: &Intake, headers: &[(&'static str, &str)]) -> Self {
            let (batches, receiver) = mpsc::channel(16);
            let mut request = Request::new(ReceiverStream::new(receiver));
            for (name, value) in headers {
                request.metadata_mut().insert(*name, value.parse().unwrap());
            }

            let channel = Channel::from_shared(format!("http://{}", intake.addr))
                .unwrap()
                .connect()
                .await
                .unwrap();
            let mut client = Grpc::new(channel);
            client.ready().await.unwrap();
            let path = http::uri::PathAndQuery::from_static(STATEFUL_STREAM_PATH);
            let codec = ProstCodec::<StatefulBatch, BatchStatus>::default();
            let acks = tokio::time::timeout(Duration::from_secs(5), client.streaming(request, path, codec))
                .await
                .expect("the stream did not open")
                .unwrap()
                .into_inner();
            Self {
                batches: Some(batches),
                acks,
            }
        }

        /// Opens a call with the three headers that Agent Data Plane's stateful transport sets.
        async fn adp(intake: &Intake) -> Self {
            let headers = [
                ("dd-api-key", "secret-api-key"),
                ("dd-content-encoding", "zstd"),
                ("dd-state-request-bytes", "5242880"),
            ];
            Self::open(intake, &headers).await
        }

        async fn send(&self, batch_id: u32, data: &[u8]) {
            let batch = StatefulBatch {
                batch_id,
                data: data.to_vec(),
            };
            // The stream may already have ended, which some tests are about.
            let _ = self.batches.as_ref().unwrap().send(batch).await;
        }

        /// What the stream gives next: an acknowledgement, the end of the stream, or the status that ended it.
        async fn next(&mut self) -> Result<Option<BatchStatus>, Status> {
            tokio::time::timeout(Duration::from_secs(5), self.acks.message())
                .await
                .expect("the stream gave neither an acknowledgement nor an end")
        }

        /// Sends a batch, and returns the id that it is acknowledged with.
        async fn ack(&mut self, batch_id: u32, data: &[u8]) -> u32 {
            self.send(batch_id, data).await;
            let ack = self.next().await.unwrap().expect("the stream ended");
            assert_eq!(ack.status, BatchState::Ok as i32);
            ack.batch_id
        }

        /// Sends a batch that has to end the stream, and returns the status that ends it.
        async fn refused(&mut self, batch_id: u32, data: &[u8]) -> Status {
            self.send(batch_id, data).await;
            self.next().await.expect_err("the batch should have ended the stream")
        }

        /// Closes the sending side, as a client does when it is done, and checks that the stream ends well.
        async fn finish(mut self) {
            self.batches = None;
            assert!(matches!(self.next().await, Ok(None)));
        }
    }

    /// What the fake decoders saw: the headers of each call, and each batch as its call's number and its id.
    #[derive(Default)]
    struct Log {
        calls: Vec<Headers>,
        batches: Vec<(usize, u32)>,
    }

    type Seen = Arc<Mutex<Log>>;

    /// A decoder that returns the metrics that it is told a batch holds, by the bytes of the batch, and refuses
    /// [`REFUSED`].
    struct Fake {
        call: usize,
        canned: Arc<Vec<(&'static [u8], Vec<Metric>)>>,
        seen: Seen,
    }

    impl BatchDecoder for Fake {
        fn decode_batch(&mut self, batch: &StatefulBatch) -> Result<Vec<Metric>, GenericError> {
            self.seen.lock().unwrap().batches.push((self.call, batch.batch_id));
            if batch.data == REFUSED {
                return Err(generic_error!("the fake decoder does not read these bytes"));
            }
            let canned = self.canned.iter().find(|(data, _)| *data == batch.data);
            Ok(canned.map(|(_, metrics)| metrics.clone()).unwrap_or_default())
        }
    }

    /// Fake decoders that return `canned` for the batches with the bytes it names, and what they saw.
    fn fakes(
        canned: Vec<(&'static [u8], Vec<Metric>)>,
    ) -> (impl Fn(&Headers) -> Box<dyn BatchDecoder> + Send + Sync + 'static, Seen) {
        let canned = Arc::new(canned);
        let seen = Seen::default();
        let shared = seen.clone();
        let make = move |headers: &Headers| -> Box<dyn BatchDecoder> {
            let mut log = shared.lock().unwrap();
            log.calls.push(headers.clone());
            Box::new(Fake {
                call: log.calls.len() - 1,
                canned: canned.clone(),
                seen: shared.clone(),
            })
        };
        (make, seen)
    }

    fn gauge(name: &str, tags: &[&str], timestamp: u64, value: f64) -> Metric {
        let tags = tags.iter().map(ToString::to_string).collect();
        Metric::new(name, tags, vec![(timestamp, MetricValue::Gauge { value })])
    }

    #[tokio::test]
    async fn acknowledges_each_batch_with_its_id_whatever_the_ids_and_the_bytes_are() {
        let intake = Intake::acknowledging().await;

        // Batch 0 is a snapshot, a call may start at any id, and the protocol reads nothing of `data`.
        let calls: [(&[u32], Vec<u8>); 4] = [
            (&[0, 1, 2, 5, 6], b"placeholder".to_vec()),
            (&[1], Vec::new()),
            (&[7, 8], vec![0xff; 64]),
            (&[1], vec![0; 2 * 1024 * 1024]),
        ];
        for (ids, data) in calls {
            let mut stream = Stream::adp(&intake).await;
            for id in ids {
                assert_eq!(stream.ack(*id, &data).await, *id);
            }
            stream.finish().await;
        }

        let router = intake.router();
        assert!(dump(&router).await.is_empty());
        assert_eq!(get(&router, "/metrics/dump_requests").await, serde_json::json!([]));
    }

    #[tokio::test]
    async fn refuses_an_id_that_does_not_come_after_the_one_before_and_says_why() {
        let intake = Intake::acknowledging().await;

        // (the ids that are acknowledged first, the id that is refused, the id it should have come after)
        for (sent, refused, after) in [
            (vec![3], 3, 3),
            (vec![1, 2, 3], 2, 3),
            (vec![5], 2, 5),
            (vec![1], 0, 1),
            (vec![u32::MAX], u32::MAX, u32::MAX),
        ] {
            let mut stream = Stream::adp(&intake).await;
            for id in &sent {
                assert_eq!(stream.ack(*id, b"data").await, *id);
            }

            let status = stream.refused(refused, b"data").await;

            assert_eq!(status.code(), tonic::Code::InvalidArgument, "{sent:?} then {refused}");
            let message = status.message();
            let expected = format!("Batch {refused} does not come after batch {after}");
            assert!(message.contains(&expected), "{message}");
            assert!(message.contains("the ids of a stream increase"), "{message}");
        }
    }

    #[tokio::test]
    async fn makes_a_decoder_when_a_call_opens_with_the_headers_of_the_call() {
        let (decoders, seen) = fakes(Vec::new());
        let intake = Intake::with(decoders).await;

        // The decoder is made when the call opens, before a batch is sent.
        let headers = [
            ("dd-api-key", "secret-api-key"),
            ("dd-content-encoding", "gzip"),
            ("dd-state-request-bytes", "1048576"),
        ];
        let mut gzip = Stream::open(&intake, &headers).await;
        assert_eq!(seen.lock().unwrap().calls.len(), 1);

        // More batches on the same call do not make more decoders, and a call with other headers makes one of its own.
        for id in [1, 2, 3] {
            gzip.ack(id, b"data").await;
        }
        let _bare = Stream::open(&intake, &[]).await;
        let calls = seen.lock().unwrap().calls.clone();
        assert_eq!(calls.len(), 2);

        // The two headers that say how to read a call arrive as sent, and the credentials do not.
        assert_eq!(calls[0]["dd-content-encoding"], "gzip");
        assert_eq!(calls[0]["dd-state-request-bytes"], "1048576");
        assert_eq!(calls[0]["dd-api-key"], "<redacted>");
        assert!(!format!("{calls:?}").contains("secret-api-key"));
        assert!(!calls[1].contains_key("dd-content-encoding") && !calls[1].contains_key("dd-state-request-bytes"));
    }

    #[tokio::test]
    async fn keeps_the_ids_and_the_decoders_of_two_calls_apart() {
        let (decoders, seen) = fakes(Vec::new());
        let intake = Intake::with(decoders).await;
        let mut first = Stream::adp(&intake).await;
        let mut second = Stream::adp(&intake).await;

        // Each call numbers its batches from the start, so the same ids arrive on both.
        for id in [1, 2, 3] {
            assert_eq!(first.ack(id, b"data").await, id);
        }
        for id in [1, 2] {
            assert_eq!(second.ack(id, b"data").await, id);
        }

        // A call that repeats an id ends, and the other goes on.
        assert_eq!(first.refused(2, b"data").await.code(), tonic::Code::InvalidArgument);
        assert_eq!(second.ack(3, b"data").await, 3);

        // Each call has a decoder of its own, and a batch refused for its id never reached one.
        assert_eq!(
            seen.lock().unwrap().batches,
            [(0, 1), (0, 2), (0, 3), (1, 1), (1, 2), (1, 3)]
        );
    }

    #[tokio::test]
    async fn keeps_what_a_decoder_returns_as_the_http_routes_keep_what_they_receive() {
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
        let tags = ["service:api", "host:web-1", "env:prod"];
        let (decoders, _) = fakes(vec![(b"web", vec![gauge("web.requests", &tags, 1_700_000_000, 2.5)])]);
        let intake = Intake::with(decoders).await;
        let router = intake.router();

        let request = http::Request::post("/api/v2/series")
            .header("user-agent", "test-sender/1.2.3")
            .body(Body::from(payload.write_to_bytes().unwrap()))
            .unwrap();
        assert_eq!(
            router.clone().oneshot(request).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        Stream::adp(&intake).await.ack(1, b"web").await;

        // The dump holds a metric from each, and they are the same metric once their tags are in order.
        let held = dump(&router).await;
        assert_eq!(held.len(), 2);
        let sorted = |metric: &Metric| {
            let (name, mut tags) = metric.context().clone().into_parts();
            tags.sort();
            Metric::new(name, tags, metric.values().to_vec())
        };
        assert_eq!(sorted(&held[0]).context().name(), "web.requests");
        assert_eq!(sorted(&held[0]), sorted(&held[1]));
    }

    #[tokio::test]
    async fn lists_each_batch_that_held_metrics_as_a_request_to_the_method() {
        let (decoders, _) = fakes(vec![
            (b"first", vec![gauge("first", &["env:prod"], 100, 1.0)]),
            (b"third", vec![gauge("third", &[], 300, 3.0)]),
        ]);
        let intake = Intake::with(decoders).await;
        let router = intake.router();
        let mut stream = Stream::adp(&intake).await;

        // The second batch holds no metrics, so it is not a request that carried any.
        stream.ack(1, b"first").await;
        stream.ack(2, b"nothing").await;
        stream.ack(3, b"third").await;

        let requests = get(&router, "/metrics/dump_requests").await;
        let requests = requests.as_array().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert_eq!(request["path"], STATEFUL_STREAM_PATH);
            assert_eq!(request["headers"]["dd-content-encoding"], "zstd");
            assert_eq!(request["headers"]["dd-state-request-bytes"], "5242880");
            assert_eq!(request["headers"]["dd-api-key"], "<redacted>");
        }
        assert_eq!(requests[0]["items"][0]["context"]["name"], "first");
        assert_eq!(requests[1]["items"][0]["context"]["name"], "third");

        // The dump shows what the requests carried, in the order that the batches came.
        let names: Vec<_> = dump(&router)
            .await
            .iter()
            .map(|m| m.context().name().to_string())
            .collect();
        assert_eq!(names, ["first", "third"]);
    }

    #[tokio::test]
    async fn numbers_the_requests_of_a_call_in_the_order_of_the_http_ones() {
        let (decoders, _) = fakes(vec![
            (b"first", vec![gauge("first", &[], 100, 1.0)]),
            (b"second", vec![gauge("second", &[], 200, 2.0)]),
        ]);
        let intake = Intake::with(decoders).await;
        let router = intake.router();
        let mut stream = Stream::adp(&intake).await;

        stream.ack(1, b"first").await;
        let body =
            r#"{"series":[{"metric":"http","points":[[150,1.0]],"tags":[],"host":"h","type":"gauge","interval":0}]}"#;
        let post = axum::http::Request::post("/api/v1/series")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        assert_eq!(
            router.clone().oneshot(post).await.unwrap().status(),
            StatusCode::ACCEPTED
        );
        stream.ack(2, b"second").await;

        let seqs = |requests: &serde_json::Value| -> Vec<u64> {
            requests
                .as_array()
                .unwrap()
                .iter()
                .map(|request| {
                    assert!(request["received_at"].is_string(), "{request}");
                    request["seq"].as_u64().unwrap()
                })
                .collect()
        };
        assert_eq!(seqs(&get(&router, "/metrics/dump_requests").await), [1, 2, 3]);
        assert_eq!(seqs(&get(&router, "/metrics/dump_requests?after=2").await), [3]);

        // One row for each sender: the call, which has the user agent of its client, and the HTTP request, which has none.
        let latest = get(&router, "/requests/latest").await;
        let rows: Vec<_> = latest
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["user_agent"].as_str().map(|ua| ua.starts_with("tonic/")),
                    row["requests"].as_u64().unwrap(),
                    row["seq"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(rows.len(), 2, "{latest}");
        assert!(rows.contains(&(Some(true), 2, 3)), "{latest}");
        assert!(rows.contains(&(None, 1, 2)), "{latest}");
    }

    #[tokio::test]
    async fn ends_the_call_when_the_decoder_refuses_a_batch_and_keeps_what_the_batches_before_it_gave() {
        let (decoders, seen) = fakes(vec![(b"first", vec![gauge("first", &[], 100, 1.0)])]);
        let intake = Intake::with(decoders).await;
        let router = intake.router();
        let mut stream = Stream::adp(&intake).await;

        stream.ack(1, b"first").await;
        let status = stream.refused(2, REFUSED).await;

        // The call ends with `INVALID_ARGUMENT`, and says which batch and what the decoder said.
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(status.message().starts_with("Batch 2: "), "{}", status.message());
        assert!(
            status.message().contains("the fake decoder does not read these bytes"),
            "{}",
            status.message()
        );
        assert_eq!(seen.lock().unwrap().batches, [(0, 1), (0, 2)]);
        assert_eq!(dump(&router).await.len(), 1);

        // Only that call ended: the client opens another one, and it is read.
        assert_eq!(Stream::adp(&intake).await.ack(1, b"first").await, 1);
        assert_eq!(dump(&router).await.len(), 2);
    }

    #[tokio::test]
    async fn reads_what_the_foldspace_client_sends_and_ends_the_call_on_a_batch_that_is_not_valid() {
        use foldspace_core::{MetricResource, MetricSeriesType, ZstdBatchCompressor};

        use self::decode::tests::{gauge, metric, series, Client};

        let intake = Intake::registered().await;
        let router = intake.router();
        let mut stream = Stream::adp(&intake).await;

        let mut client = Client::new(ZstdBatchCompressor::new(3));
        let mut batches = client.send(vec![series(
            "e2e.count",
            MetricSeriesType::Count,
            &["env:prod"],
            &[(100, 1.0)],
        )
        .with_resources(vec![MetricResource::new("host", "web-1")])]);
        batches.extend(client.send(vec![gauge("e2e.gauge", &["env:prod"], &[(200, 2.5)])]));
        for batch in &batches {
            assert_eq!(stream.ack(batch.batch_id, &batch.data).await, batch.batch_id);
        }

        // The dump holds what the client was given, with the host as a tag, as it holds what an HTTP request carries.
        assert_eq!(
            dump(&router).await,
            [
                metric(
                    "e2e.count",
                    &["env:prod", "host:web-1"],
                    vec![(100, MetricValue::Count { value: 1.0 })]
                ),
                metric(
                    "e2e.gauge",
                    &["env:prod"],
                    vec![(200, MetricValue::Gauge { value: 2.5 })]
                ),
            ]
        );
        let requests = get(&router, "/metrics/dump_requests").await;
        assert_eq!(requests.as_array().unwrap().len(), 2, "{requests}");
        assert_eq!(requests[0]["path"], STATEFUL_STREAM_PATH);
        let latest = get(&router, "/requests/latest").await;
        assert_eq!(
            (latest[0]["route"].as_str(), latest[0]["requests"].as_u64()),
            (Some("metrics"), Some(2))
        );

        // A batch that cannot be read ends the call, and what the call gave before it stays.
        let next = batches.last().unwrap().batch_id + 1;
        let status = stream.refused(next, b"not zstd").await;
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(status.message().contains(&format!("Batch {next}")), "{status}");
        assert_eq!(dump(&router).await.len(), 2);
    }

    #[tokio::test]
    async fn keeps_the_batches_of_the_stream_as_they_were_sent_in_the_dump_of_the_grpc_listener() {
        let intake = Intake::acknowledging().await;
        let mut stream = Stream::adp(&intake).await;
        stream.ack(0, b"snapshot").await;
        stream.ack(1, b"data").await;

        let calls = get(&build_dump_router(intake.grpc.clone()), "/grpc/dump_requests").await;
        let calls = calls.as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["path"], STATEFUL_STREAM_PATH);
        assert_eq!(calls[0]["headers"]["dd-api-key"], "<redacted>");

        let kept: Vec<(u32, Vec<u8>)> = calls[0]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| {
                let bytes = STANDARD.decode(message.as_str().unwrap()).unwrap();
                let batch = StatefulBatch::decode(bytes.as_slice()).unwrap();
                (batch.batch_id, batch.data)
            })
            .collect();
        assert_eq!(kept, [(0, b"snapshot".to_vec()), (1, b"data".to_vec())]);
    }
}
