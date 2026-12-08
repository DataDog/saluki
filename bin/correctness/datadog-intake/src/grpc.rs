//! An opt-in gRPC listener for the mock intake.
//!
//! The listener serves the `datadog.intake.stateful.StatefulIntake` service. It accepts every batch of a stream
//! without decoding the batch's `data`, acknowledges the batches in the order that they arrive, and keeps what it saw
//! of each stream: the headers of the call, and the id and size of each batch. The HTTP side of the intake serves that
//! record at `/grpc/dump_requests`, next to the other dump routes.
//!
//! Nothing here starts unless the intake is given a gRPC listen address.

use std::{
    collections::BTreeMap,
    pin::Pin,
    sync::{Arc, Mutex},
};

use axum::{extract::State, routing::get, Json, Router};
use serde::Serialize;
use tokio::net::TcpListener;
use tokio_stream::{wrappers::TcpListenerStream, Stream};
use tonic::{
    metadata::{KeyAndValueRef, MetadataMap},
    transport::Server,
    Request, Response, Status, Streaming,
};
use tracing::{debug, info};

/// The generated messages and service of the transport layer. See the `.proto` file for what they are.
#[allow(missing_docs)]
mod proto {
    include!(concat!(env!("OUT_DIR"), "/datadog.intake.stateful.rs"));
}

use self::proto::{
    batch_status::Status as AckStatus,
    stateful_intake_server::{StatefulIntake, StatefulIntakeServer},
    BatchStatus, StatefulBatch, StatelessRequest, StatelessResponse,
};

/// The path of the method that carries a stream of batches, as it appears on the wire.
const STATEFUL_STREAM_PATH: &str = "/datadog.intake.stateful.StatefulIntake/StatefulStream";

/// The largest message that the listener accepts. A batch holds at most 5 MiB once decompressed, so a compressed batch
/// fits with room to spare.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Headers that carry credentials. Their values are not kept.
const REDACTED_HEADERS: [&str; 3] = ["dd-api-key", "dd-application-key", "authorization"];

/// What the intake saw of one stream.
#[derive(Clone, Debug, Serialize)]
pub struct StreamRecord {
    /// The path of the method that the stream called.
    path: &'static str,

    /// The headers of the call, by name. The values of credentials are replaced.
    headers: BTreeMap<String, String>,

    /// The batches of the stream, in the order that they arrived.
    batches: Vec<BatchRecord>,
}

/// What the intake saw of one batch.
#[derive(Clone, Debug, Serialize)]
pub struct BatchRecord {
    /// The id that the client gave the batch.
    batch_id: u32,

    /// The size of the batch's `data`, in bytes.
    data_len: usize,
}

/// The streams that the listener has seen.
#[derive(Clone)]
pub struct GrpcIntakeState {
    streams: Arc<Mutex<Vec<StreamRecord>>>,
}

impl GrpcIntakeState {
    /// Creates a state that has seen no streams.
    pub fn new() -> Self {
        Self {
            streams: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Dumps the streams, in the order that they opened.
    pub fn dump_requests(&self) -> Vec<StreamRecord> {
        self.streams.lock().unwrap().clone()
    }

    /// Records a stream that opened, and returns where to find it again.
    fn open_stream(&self, headers: BTreeMap<String, String>) -> usize {
        let mut streams = self.streams.lock().unwrap();
        streams.push(StreamRecord {
            path: STATEFUL_STREAM_PATH,
            headers,
            batches: Vec::new(),
        });
        streams.len() - 1
    }

    /// Records a batch of the stream that `open_stream` returned `stream` for.
    fn record_batch(&self, stream: usize, batch_id: u32, data_len: usize) {
        self.streams.lock().unwrap()[stream]
            .batches
            .push(BatchRecord { batch_id, data_len });
    }
}

/// The service: it accepts streams of batches and acknowledges them.
struct GrpcIntake {
    state: GrpcIntakeState,
}

#[tonic::async_trait]
impl StatefulIntake for GrpcIntake {
    type StatefulStreamStream = Pin<Box<dyn Stream<Item = Result<BatchStatus, Status>> + Send>>;

    async fn stateful_stream(
        &self, request: Request<Streaming<StatefulBatch>>,
    ) -> Result<Response<Self::StatefulStreamStream>, Status> {
        let stream = self.state.open_stream(capture_headers(request.metadata()));
        info!(stream, "Accepted a gRPC stream.");

        let state = self.state.clone();
        let mut inbound = request.into_inner();
        let outbound = async_stream::try_stream! {
            while let Some(batch) = inbound.message().await? {
                debug!(stream, batch_id = batch.batch_id, data_len = batch.data.len(), "Received a batch.");
                state.record_batch(stream, batch.batch_id, batch.data.len());
                yield BatchStatus {
                    batch_id: batch.batch_id,
                    status: AckStatus::Ok as i32,
                };
            }
        };

        Ok(Response::new(Box::pin(outbound)))
    }

    async fn stateless(&self, _: Request<StatelessRequest>) -> Result<Response<StatelessResponse>, Status> {
        Err(Status::unimplemented(
            "The mock intake does not implement the stateless call.",
        ))
    }
}

/// Copies the headers of a call, without the values of credentials.
fn capture_headers(metadata: &MetadataMap) -> BTreeMap<String, String> {
    metadata
        .iter()
        .filter_map(|entry| match entry {
            KeyAndValueRef::Ascii(key, value) => {
                let name = key.as_str();
                let value = if REDACTED_HEADERS.contains(&name) {
                    "<redacted>"
                } else {
                    value.to_str().unwrap_or("<not text>")
                };
                Some((name.to_string(), value.to_string()))
            }
            KeyAndValueRef::Binary(..) => None,
        })
        .collect()
}

/// Serves gRPC on `listener`, until the future is dropped or the listener fails.
///
/// The server speaks plain HTTP/2, which is what the Agent and ADP expect of an endpoint that is not TLS.
pub async fn serve(listener: TcpListener, state: GrpcIntakeState) -> Result<(), tonic::transport::Error> {
    Server::builder()
        .add_service(StatefulIntakeServer::new(GrpcIntake { state }).max_decoding_message_size(MAX_MESSAGE_BYTES))
        .serve_with_incoming(TcpListenerStream::new(listener))
        .await
}

/// Builds the HTTP route that dumps what the gRPC listener saw.
pub fn build_dump_router(state: GrpcIntakeState) -> Router {
    Router::new()
        .route("/grpc/dump_requests", get(handle_dump_requests))
        .with_state(state)
}

async fn handle_dump_requests(State(state): State<GrpcIntakeState>) -> Json<Vec<StreamRecord>> {
    Json(state.dump_requests())
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request as HttpRequest, StatusCode},
    };
    use http_body_util::BodyExt as _;
    use tonic::transport::Channel;
    use tower::ServiceExt as _;

    use super::{proto::stateful_intake_client::StatefulIntakeClient, *};

    /// Starts the listener on a free port, and returns a client of it and the state it keeps.
    async fn start() -> (StatefulIntakeClient<Channel>, GrpcIntakeState) {
        let state = GrpcIntakeState::new();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, state.clone()));

        let channel = Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        (StatefulIntakeClient::new(channel), state)
    }

    fn batches(sizes: &[usize]) -> impl Stream<Item = StatefulBatch> {
        let batches: Vec<_> = sizes
            .iter()
            .enumerate()
            .map(|(id, size)| StatefulBatch {
                batch_id: id as u32,
                data: vec![7; *size],
            })
            .collect();
        tokio_stream::iter(batches)
    }

    async fn acknowledged_ids(mut acks: Streaming<BatchStatus>) -> Vec<u32> {
        let mut ids = Vec::new();
        while let Some(ack) = acks.message().await.unwrap() {
            assert_eq!(ack.status, AckStatus::Ok as i32);
            ids.push(ack.batch_id);
        }
        ids
    }

    #[tokio::test]
    async fn acknowledges_batches_in_order_and_records_them() {
        let (mut client, state) = start().await;

        let mut request = Request::new(batches(&[1, 20, 300]));
        request.metadata_mut().insert("dd-api-key", "secret".parse().unwrap());
        request
            .metadata_mut()
            .insert("dd-content-encoding", "zstd".parse().unwrap());
        let acks = client.stateful_stream(request).await.unwrap().into_inner();

        assert_eq!(acknowledged_ids(acks).await, [0, 1, 2]);

        let streams = state.dump_requests();
        assert_eq!(streams.len(), 1);
        assert_eq!(
            streams[0].path,
            "/datadog.intake.stateful.StatefulIntake/StatefulStream"
        );
        let sizes: Vec<_> = streams[0].batches.iter().map(|b| (b.batch_id, b.data_len)).collect();
        assert_eq!(sizes, [(0, 1), (1, 20), (2, 300)]);
        assert_eq!(streams[0].headers["dd-content-encoding"], "zstd");
    }

    #[tokio::test]
    async fn does_not_keep_credentials() {
        let (mut client, state) = start().await;

        let mut request = Request::new(batches(&[1]));
        request.metadata_mut().insert("dd-api-key", "secret".parse().unwrap());
        let acks = client.stateful_stream(request).await.unwrap().into_inner();
        acknowledged_ids(acks).await;

        let streams = state.dump_requests();
        assert_eq!(streams[0].headers["dd-api-key"], "<redacted>");
        assert!(!serde_json::to_string(&streams).unwrap().contains("secret"));
    }

    #[tokio::test]
    async fn records_each_stream_separately() {
        let (mut client, state) = start().await;

        for sizes in [&[5][..], &[6, 7][..]] {
            let acks = client
                .stateful_stream(Request::new(batches(sizes)))
                .await
                .unwrap()
                .into_inner();
            acknowledged_ids(acks).await;
        }

        let streams = state.dump_requests();
        assert_eq!(streams.len(), 2);
        assert_eq!(streams[0].batches.len(), 1);
        assert_eq!(streams[1].batches.len(), 2);
    }

    #[tokio::test]
    async fn accepts_a_batch_larger_than_the_default_message_limit() {
        let (mut client, state) = start().await;

        // The default limit of tonic is 4 MiB, and a compressed batch can be bigger than that.
        let acks = client
            .stateful_stream(Request::new(batches(&[6 * 1024 * 1024])))
            .await
            .unwrap()
            .into_inner();

        assert_eq!(acknowledged_ids(acks).await, [0]);
        assert_eq!(state.dump_requests()[0].batches[0].data_len, 6 * 1024 * 1024);
    }

    #[tokio::test]
    async fn answers_the_stateless_call_as_unimplemented() {
        let (mut client, _state) = start().await;

        let status = client
            .stateless(Request::new(StatelessRequest::default()))
            .await
            .unwrap_err();

        assert_eq!(status.code(), tonic::Code::Unimplemented);
    }

    #[tokio::test]
    async fn serves_what_it_saw_over_http() {
        let (mut client, state) = start().await;
        let acks = client
            .stateful_stream(Request::new(batches(&[4])))
            .await
            .unwrap()
            .into_inner();
        acknowledged_ids(acks).await;

        let response = build_dump_router(state)
            .oneshot(HttpRequest::get("/grpc/dump_requests").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let streams: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(streams[0]["path"], STATEFUL_STREAM_PATH);
        assert_eq!(streams[0]["batches"][0]["batch_id"], 0);
        assert_eq!(streams[0]["batches"][0]["data_len"], 4);
    }
}
