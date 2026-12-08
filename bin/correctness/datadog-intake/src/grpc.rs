//! An opt-in gRPC listener for the mock intake.
//!
//! The listener knows no service. It accepts a call to any method path, and treats every message of the call as raw
//! bytes: it never decodes one. For each call it keeps the method path, the headers, and the messages, and the HTTP
//! side of the intake serves that record at `/grpc/dump_requests`, next to the other dump routes. The messages are
//! there as the sender wrote them, so any pipeline that sends protobuf over gRPC can be read back from the record.
//!
//! A call to a method that nothing handles ends with `UNIMPLEMENTED`, after the listener has read and kept every
//! message of it. A decoder for a method registers a [`MessageHandler`] for its path, and answers the messages itself.
//!
//! Nothing here starts unless the intake is given a gRPC listen address.

use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use axum::{
    extract::{Request, State},
    response::{IntoResponse as _, Response},
    routing::get,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use bytes::{Buf as _, BufMut as _, Bytes};
use http::HeaderMap;
use serde::{Serialize, Serializer};
use tokio::net::TcpListener;
use tokio_stream::{wrappers::TcpListenerStream, Stream};
use tonic::{
    codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder},
    server::{Grpc, StreamingService},
    service::Routes,
    transport::Server,
    Request as GrpcRequest, Response as GrpcResponse, Status, Streaming,
};
use tracing::{debug, info};

/// The largest message that the listener accepts. A compressed batch of telemetry is well below this, and tonic's
/// own default of 4 MiB would turn a larger one away.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Headers that carry credentials. Their values are not kept.
const REDACTED_HEADERS: [&str; 3] = ["dd-api-key", "dd-application-key", "authorization"];

/// Answers the messages of a call to one method.
///
/// The listener calls the handler once for each message of the call, in the order that the messages arrive, and sends
/// the messages it returns back to the caller, in order. That is enough for a unary call, which gets one reply, and
/// for a stream that is acknowledged message by message. A call with a handler ends with `OK` when the caller closes
/// its side, and with the status of the first message that a handler refuses.
// Nothing registers a handler yet: this is where a decoder for a method plugs in, and the tests use it.
#[cfg_attr(not(test), allow(dead_code))]
pub trait MessageHandler: Send + Sync + 'static {
    /// Handles one message of a call, and returns the messages to send back for it.
    ///
    /// # Errors
    ///
    /// If the message cannot be handled, the status that ends the call.
    fn handle(&self, message: &Bytes) -> Result<Vec<Bytes>, Status>;
}

/// What the intake saw of one call.
#[derive(Clone, Debug, Serialize)]
pub struct CallRecord {
    /// The path of the method that the call named, such as `/package.Service/Method`.
    path: String,

    /// The headers of the call, by name. The values of credentials are replaced.
    headers: BTreeMap<String, String>,

    /// The messages of the call, as the sender wrote them, in the order that they arrived. The dump shows each as
    /// base64.
    #[serde(serialize_with = "as_base64")]
    messages: Vec<Bytes>,
}

fn as_base64<S: Serializer>(messages: &[Bytes], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(messages.iter().map(|message| STANDARD.encode(message)))
}

/// The calls that the listener has seen, and the handlers that answer them.
#[derive(Clone)]
pub struct GrpcIntakeState {
    calls: Arc<Mutex<Vec<CallRecord>>>,
    handlers: Arc<HashMap<String, Arc<dyn MessageHandler>>>,
}

impl GrpcIntakeState {
    /// Creates a state that has seen no calls and has no handlers.
    pub fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            handlers: Arc::new(HashMap::new()),
        }
    }

    /// Returns the state with `handler` answering the calls to `path`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_handler(self, path: impl Into<String>, handler: impl MessageHandler) -> Self {
        let mut handlers = (*self.handlers).clone();
        handlers.insert(path.into(), Arc::new(handler));
        Self {
            handlers: Arc::new(handlers),
            ..self
        }
    }

    /// Dumps the calls, in the order that they opened.
    pub fn dump_requests(&self) -> Vec<CallRecord> {
        self.calls.lock().unwrap().clone()
    }

    /// Records a call that opened, and returns where to find it again.
    fn open_call(&self, path: &str, headers: BTreeMap<String, String>) -> usize {
        let mut calls = self.calls.lock().unwrap();
        calls.push(CallRecord {
            path: path.to_string(),
            headers,
            messages: Vec::new(),
        });
        calls.len() - 1
    }

    /// Records a message of the call that `open_call` returned `call` for.
    fn record_message(&self, call: usize, message: Bytes) {
        self.calls.lock().unwrap()[call].messages.push(message);
    }
}

/// The messages of every call are bytes, whatever they carry.
#[derive(Clone, Copy, Debug, Default)]
struct RawCodec;

impl Codec for RawCodec {
    type Encode = Bytes;
    type Decode = Bytes;
    type Encoder = Self;
    type Decoder = Self;

    fn encoder(&mut self) -> Self::Encoder {
        Self
    }

    fn decoder(&mut self) -> Self::Decoder {
        Self
    }
}

impl Encoder for RawCodec {
    type Item = Bytes;
    type Error = Status;

    fn encode(&mut self, item: Self::Item, dst: &mut EncodeBuf<'_>) -> Result<(), Self::Error> {
        dst.put_slice(&item);
        Ok(())
    }
}

impl Decoder for RawCodec {
    type Item = Bytes;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Self::Item>, Self::Error> {
        Ok(Some(src.copy_to_bytes(src.remaining())))
    }
}

/// One call: it keeps what the call sends, and answers it with the handler of its path, if there is one.
struct Call {
    state: GrpcIntakeState,
    path: String,
    headers: BTreeMap<String, String>,
}

impl StreamingService<Bytes> for Call {
    type Response = Bytes;
    type ResponseStream = Pin<Box<dyn Stream<Item = Result<Bytes, Status>> + Send>>;
    type Future = Pin<Box<dyn Future<Output = Result<GrpcResponse<Self::ResponseStream>, Status>> + Send>>;

    fn call(&mut self, request: GrpcRequest<Streaming<Bytes>>) -> Self::Future {
        let state = self.state.clone();
        let path = self.path.clone();
        let call = state.open_call(&path, std::mem::take(&mut self.headers));
        let handler = state.handlers.get(&path).cloned();
        info!(call, path, handled = handler.is_some(), "Accepted a gRPC call.");

        Box::pin(async move {
            let mut inbound = request.into_inner();
            let outbound = async_stream::try_stream! {
                while let Some(message) = inbound.message().await? {
                    debug!(call, len = message.len(), "Received a message.");
                    state.record_message(call, message.clone());
                    if let Some(handler) = &handler {
                        for reply in handler.handle(&message)? {
                            yield reply;
                        }
                    }
                }
                if handler.is_none() {
                    Err::<(), _>(Status::unimplemented(format!("The mock intake has no handler for {path}.")))?;
                }
            };
            Ok(GrpcResponse::new(Box::pin(outbound) as Self::ResponseStream))
        })
    }
}

/// Serves any gRPC call that arrives, whatever its path.
async fn handle_call(State(state): State<GrpcIntakeState>, request: Request) -> Response {
    let path = request.uri().path().to_string();
    let headers = capture_headers(request.headers());
    let call = Call { state, path, headers };

    Grpc::new(RawCodec)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .streaming(call, request)
        .await
        .into_response()
}

/// Copies the headers of a call, without the values of credentials.
fn capture_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            let name = name.as_str();
            let value = if REDACTED_HEADERS.contains(&name) {
                "<redacted>"
            } else {
                value.to_str().unwrap_or("<not text>")
            };
            (name.to_string(), value.to_string())
        })
        .collect()
}

/// Serves gRPC on `listener`, until the future is dropped or the listener fails.
///
/// The server speaks plain HTTP/2, which is what a client expects of an endpoint that is not TLS.
pub async fn serve(listener: TcpListener, state: GrpcIntakeState) -> Result<(), tonic::transport::Error> {
    let router = Router::new().fallback(handle_call).with_state(state);

    Server::builder()
        .add_routes(Routes::from(router))
        .serve_with_incoming(TcpListenerStream::new(listener))
        .await
}

/// Builds the HTTP route that dumps what the gRPC listener saw.
pub fn build_dump_router(state: GrpcIntakeState) -> Router {
    Router::new()
        .route("/grpc/dump_requests", get(handle_dump_requests))
        .with_state(state)
}

async fn handle_dump_requests(State(state): State<GrpcIntakeState>) -> Json<Vec<CallRecord>> {
    Json(state.dump_requests())
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::StatusCode};
    use http_body_util::BodyExt as _;
    use tonic::{client::Grpc as GrpcClient, transport::Channel};
    use tower::ServiceExt as _;

    use super::*;

    const ANY_METHOD: &str = "/example.Anything/AnyMethod";
    const OTHER_METHOD: &str = "/example.Other/OtherMethod";

    /// Answers every message with its bytes reversed, and one more message that says how long it was.
    struct Reverser;

    impl MessageHandler for Reverser {
        fn handle(&self, message: &Bytes) -> Result<Vec<Bytes>, Status> {
            let reversed: Vec<u8> = message.iter().rev().copied().collect();
            Ok(vec![
                Bytes::from(reversed),
                Bytes::from(format!("len={}", message.len()).into_bytes()),
            ])
        }
    }

    /// Refuses a message that says `refuse`.
    struct Refuser;

    impl MessageHandler for Refuser {
        fn handle(&self, message: &Bytes) -> Result<Vec<Bytes>, Status> {
            if message.as_ref() == b"refuse" {
                Err(Status::invalid_argument("refused"))
            } else {
                Ok(vec![message.clone()])
            }
        }
    }

    /// Starts the listener on a free port, and returns a client of it and the state it keeps.
    async fn start(state: GrpcIntakeState) -> (GrpcClient<Channel>, GrpcIntakeState) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, state.clone()));

        let channel = Channel::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        (GrpcClient::new(channel), state)
    }

    /// Calls `path` with `messages`, and returns what the listener answered, up to the status that ended the call.
    async fn call(
        client: &mut GrpcClient<Channel>, path: &'static str,
        request: GrpcRequest<impl Stream<Item = Bytes> + Send + 'static>,
    ) -> (Vec<Bytes>, Option<Status>) {
        client.ready().await.unwrap();
        let mut replies = client
            .streaming(request, http::uri::PathAndQuery::from_static(path), RawCodec)
            .await
            .unwrap()
            .into_inner();

        let mut received = Vec::new();
        loop {
            match replies.message().await {
                Ok(Some(reply)) => received.push(reply),
                Ok(None) => return (received, None),
                Err(status) => return (received, Some(status)),
            }
        }
    }

    fn messages(messages: &[&[u8]]) -> GrpcRequest<impl Stream<Item = Bytes>> {
        GrpcRequest::new(tokio_stream::iter(
            messages.iter().map(|m| Bytes::copy_from_slice(m)).collect::<Vec<_>>(),
        ))
    }

    #[tokio::test]
    async fn keeps_every_message_of_a_call_to_a_method_it_knows_nothing_about() {
        let (mut client, state) = start(GrpcIntakeState::new()).await;

        let (replies, status) = call(&mut client, ANY_METHOD, messages(&[b"first", b"\x00\x01\xff", b""])).await;

        assert!(replies.is_empty());
        assert_eq!(status.unwrap().code(), tonic::Code::Unimplemented);
        let calls = state.dump_requests();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path, ANY_METHOD);
        let kept: Vec<&[u8]> = calls[0].messages.iter().map(AsRef::as_ref).collect();
        assert_eq!(kept, [&b"first"[..], &b"\x00\x01\xff"[..], &b""[..]]);
    }

    #[tokio::test]
    async fn answers_each_message_with_the_handler_of_the_path() {
        let state = GrpcIntakeState::new().with_handler(ANY_METHOD, Reverser);
        let (mut client, state) = start(state).await;

        let (replies, status) = call(&mut client, ANY_METHOD, messages(&[b"abc", b"xy"])).await;

        assert!(status.is_none());
        let replies: Vec<&[u8]> = replies.iter().map(AsRef::as_ref).collect();
        assert_eq!(replies, [&b"cba"[..], &b"len=3"[..], &b"yx"[..], &b"len=2"[..]]);
        // The handler answers the call, and the call is still kept.
        assert_eq!(state.dump_requests()[0].messages.len(), 2);
    }

    #[tokio::test]
    async fn gives_each_path_its_own_handler_and_leaves_the_others_unhandled() {
        let state = GrpcIntakeState::new().with_handler(ANY_METHOD, Reverser);
        let (mut client, _state) = start(state).await;

        let (_, handled) = call(&mut client, ANY_METHOD, messages(&[b"a"])).await;
        let (_, unhandled) = call(&mut client, OTHER_METHOD, messages(&[b"a"])).await;

        assert!(handled.is_none());
        assert_eq!(unhandled.unwrap().code(), tonic::Code::Unimplemented);
    }

    #[tokio::test]
    async fn ends_the_call_with_the_status_a_handler_refuses_with() {
        let state = GrpcIntakeState::new().with_handler(ANY_METHOD, Refuser);
        let (mut client, state) = start(state).await;

        let (replies, status) = call(&mut client, ANY_METHOD, messages(&[b"ok", b"refuse", b"never"])).await;

        assert_eq!(replies, [Bytes::from_static(b"ok")]);
        assert_eq!(status.unwrap().code(), tonic::Code::InvalidArgument);
        // The message that was refused is kept. The one after it was not read.
        assert_eq!(state.dump_requests()[0].messages.len(), 2);
    }

    #[tokio::test]
    async fn does_not_keep_credentials_and_keeps_the_other_headers() {
        let (mut client, state) = start(GrpcIntakeState::new()).await;

        let mut request = messages(&[b"x"]);
        request.metadata_mut().insert("dd-api-key", "secret".parse().unwrap());
        request
            .metadata_mut()
            .insert("authorization", "Bearer secret".parse().unwrap());
        request
            .metadata_mut()
            .insert("dd-content-encoding", "zstd".parse().unwrap());
        call(&mut client, ANY_METHOD, request).await;

        let calls = state.dump_requests();
        assert_eq!(calls[0].headers["dd-api-key"], "<redacted>");
        assert_eq!(calls[0].headers["authorization"], "<redacted>");
        assert_eq!(calls[0].headers["dd-content-encoding"], "zstd");
        assert!(!serde_json::to_string(&calls).unwrap().contains("secret"));
    }

    #[tokio::test]
    async fn records_each_call_separately() {
        let (mut client, state) = start(GrpcIntakeState::new()).await;

        call(&mut client, ANY_METHOD, messages(&[b"one"])).await;
        call(&mut client, OTHER_METHOD, messages(&[b"two", b"three"])).await;

        let calls = state.dump_requests();
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].path.as_str(), calls[0].messages.len()), (ANY_METHOD, 1));
        assert_eq!((calls[1].path.as_str(), calls[1].messages.len()), (OTHER_METHOD, 2));
    }

    #[tokio::test]
    async fn accepts_a_message_larger_than_the_default_limit() {
        let (mut client, state) = start(GrpcIntakeState::new()).await;

        // The default limit of tonic is 4 MiB, and a compressed batch of telemetry can be bigger than that.
        let big = vec![7_u8; 6 * 1024 * 1024];
        let (_, status) = call(&mut client, ANY_METHOD, messages(&[&big])).await;

        assert_eq!(status.unwrap().code(), tonic::Code::Unimplemented);
        assert_eq!(state.dump_requests()[0].messages[0].len(), big.len());
    }

    #[tokio::test]
    async fn serves_what_it_saw_over_http() {
        let (mut client, state) = start(GrpcIntakeState::new()).await;
        call(&mut client, ANY_METHOD, messages(&[b"hello"])).await;

        let response = build_dump_router(state)
            .oneshot(http::Request::get("/grpc/dump_requests").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let calls: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(calls[0]["path"], ANY_METHOD);
        let message = calls[0]["messages"][0].as_str().unwrap();
        assert_eq!(STANDARD.decode(message).unwrap(), b"hello");
    }
}
