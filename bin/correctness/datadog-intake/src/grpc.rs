//! An opt-in gRPC listener for the mock intake.
//!
//! The listener knows no service. It accepts a call to any method path, and treats every message of a call as raw
//! bytes: only a decoder, if the method has one, reads them. For each call it keeps the method path, the headers, and
//! the messages, and the HTTP side of the intake serves that record at `/grpc/dump_requests`, next to the other dump
//! routes. The messages are there as the sender wrote them.
//!
//! A sender may compress the messages of a call, with gzip or zstd, which is what the `grpc-encoding` header says. The
//! listener accepts them, and keeps each message as it is once decompressed, which is what a decoder needs. The header
//! is kept with the others.
//!
//! A decoder for a method implements [`method::Method`], with the protobuf messages of the method as its types, and is
//! registered with [`GrpcIntakeState::with_method`]: the listener starts a new call of it for each call it gets, so a
//! call keeps its own state, and answers the messages with what the call returns.
//!
//! A call to a method that nothing handles is answered at once with `UNIMPLEMENTED`, which names the way to fix it, and
//! the intake logs a warning. The call is kept, with its path and headers, but its messages are not read, so a sender
//! that never closes its stream, as a stream that waits for acknowledgements does not, is not left waiting for an answer
//! that only a half-close would bring.
//!
//! The protocols that a case can turn on are listed in [`protocols`], by name.
//!
//! Nothing here starts unless the intake is given a gRPC listen address.

use std::{
    collections::HashMap,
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
    codec::{Codec, CompressionEncoding, DecodeBuf, Decoder, EncodeBuf, Encoder},
    server::{Grpc, StreamingService},
    service::Routes,
    transport::Server,
    Request as GrpcRequest, Response as GrpcResponse, Status, Streaming,
};
use tracing::{debug, info, warn};

pub mod method;
pub mod protocols;
mod stateful_metrics;
use self::method::{GrpcMethod, Headers, Method};

/// The largest message that the listener accepts. A compressed batch of telemetry is well below this, and tonic's
/// own default of 4 MiB would turn a larger one away.
const MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024;

/// Headers that carry credentials. Their values are not kept.
const REDACTED_HEADERS: [&str; 3] = ["dd-api-key", "dd-application-key", "authorization"];

/// What the intake saw of one call.
#[derive(Clone, Debug, Serialize)]
pub struct CallRecord {
    /// The path of the method that the call named, such as `/package.Service/Method`.
    path: String,

    /// The headers of the call, by name. The values of credentials are replaced.
    headers: Headers,

    /// The messages of the call, as the sender wrote them, in the order that they arrived. The dump shows each as
    /// base64. A call to a method that nothing handles is not read, so it has none.
    #[serde(serialize_with = "as_base64")]
    messages: Vec<Bytes>,
}

fn as_base64<S: Serializer>(messages: &[Bytes], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(messages.iter().map(|message| STANDARD.encode(message)))
}

/// The calls that the listener has seen, and the methods that answer them.
#[derive(Clone)]
pub struct GrpcIntakeState {
    calls: Arc<Mutex<Vec<CallRecord>>>,
    methods: Arc<HashMap<String, Arc<dyn GrpcMethod>>>,
}

impl GrpcIntakeState {
    /// Creates a state that has seen no calls and has no methods.
    pub fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            methods: Arc::new(HashMap::new()),
        }
    }

    /// Returns the state with `method` answering the calls to its path. A method of the same path that was there
    /// before is replaced.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn with_method<M: Method>(self, method: M) -> Self {
        let mut methods = (*self.methods).clone();
        methods.insert(M::PATH.to_string(), Arc::new(method));
        Self {
            methods: Arc::new(methods),
            ..self
        }
    }

    /// Dumps the calls, in the order that they opened.
    pub fn dump_requests(&self) -> Vec<CallRecord> {
        self.calls.lock().unwrap().clone()
    }

    /// Records a call that opened, and returns where to find it again.
    fn open_call(&self, path: &str, headers: Headers) -> usize {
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

/// One call: it keeps what the call sends, and answers it with the method of its path, if there is one.
struct CallService {
    state: GrpcIntakeState,
    path: String,
    headers: Headers,
}

impl StreamingService<Bytes> for CallService {
    type Response = Bytes;
    type ResponseStream = Pin<Box<dyn Stream<Item = Result<Bytes, Status>> + Send>>;
    type Future = Pin<Box<dyn Future<Output = Result<GrpcResponse<Self::ResponseStream>, Status>> + Send>>;

    fn call(&mut self, request: GrpcRequest<Streaming<Bytes>>) -> Self::Future {
        let state = self.state.clone();
        let path = self.path.clone();
        // The call is the method's own: nothing of it is shared with another call, and it ends with this one.
        let handler = state.methods.get(&path).map(|method| method.start_call(&self.headers));
        let call = state.open_call(&path, std::mem::take(&mut self.headers));

        let Some(mut handler) = handler else {
            // Nothing reads this call, so there is nothing to wait for: answer now. A sender that keeps its stream open
            // would otherwise get no status until its own deadline, and look slow when what it lacks is a decoder.
            warn!(call, path, "A gRPC call named a method that no protocol handles.");
            let status = Status::unimplemented(format!(
                "The mock intake has no protocol for {path}. Name one with `with: {{grpc: {{methods: [...]}}}}`."
            ));
            return Box::pin(async move { Err(status) });
        };
        info!(call, path, "Accepted a gRPC call.");

        Box::pin(async move {
            let mut inbound = request.into_inner();
            let outbound = async_stream::try_stream! {
                while let Some(message) = inbound.message().await? {
                    debug!(call, len = message.len(), "Received a message.");
                    state.record_message(call, message.clone());
                    for reply in handler.on_message(message)? {
                        yield reply;
                    }
                }
                for reply in handler.on_close()? {
                    yield reply;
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
    let call = CallService { state, path, headers };

    // Without these, tonic turns a compressed call away before the call is recorded, and a case would see nothing
    // arrive and not a payload that arrived compressed.
    Grpc::new(RawCodec)
        .accept_compressed(CompressionEncoding::Gzip)
        .accept_compressed(CompressionEncoding::Zstd)
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
        .streaming(call, request)
        .await
        .into_response()
}

/// Copies the headers of a call, without the values of credentials.
///
/// A header that the call sets more than once is kept as one value, with the values in the order that they were sent,
/// joined by commas, which is how gRPC reads repeated metadata.
fn capture_headers(headers: &HeaderMap) -> Headers {
    headers
        .keys()
        .map(|name| {
            let name = name.as_str();
            let value = if REDACTED_HEADERS.contains(&name) {
                "<redacted>".to_string()
            } else {
                headers
                    .get_all(name)
                    .iter()
                    .map(|value| value.to_str().unwrap_or("<not text>"))
                    .collect::<Vec<_>>()
                    .join(",")
            };
            (name.to_string(), value)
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
    use prost::Message as _;
    use tonic::{client::Grpc as GrpcClient, transport::Channel};
    use tower::ServiceExt as _;

    use super::{
        method::{Method, TypedCall},
        *,
    };

    const ANY_METHOD: &str = "/example.Anything/AnyMethod";
    const OTHER_METHOD: &str = "/example.Other/OtherMethod";

    /// A request and a response that are protobuf, without a `.proto` file.
    #[derive(Clone, PartialEq, prost::Message)]
    struct Greeting {
        #[prost(string, tag = "1")]
        name: String,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct Welcome {
        #[prost(string, tag = "1")]
        text: String,
        #[prost(uint32, tag = "2")]
        seen: u32,
    }

    /// A method that welcomes each greeting and counts the greetings of the call so far, and that says goodbye when
    /// the call closes. The count is the state of one call.
    struct Welcomer;

    impl Method for Welcomer {
        const PATH: &'static str = "/example.Welcomer/Welcome";
        type Request = Greeting;
        type Response = Welcome;
        type Call = Welcoming;

        fn start(&self, headers: &Headers) -> Welcoming {
            Welcoming {
                encoding: headers.get("dd-content-encoding").cloned().unwrap_or_default(),
                api_key: headers.get("dd-api-key").cloned().unwrap_or_default(),
                seen: 0,
            }
        }
    }

    struct Welcoming {
        encoding: String,
        api_key: String,
        seen: u32,
    }

    impl TypedCall<Greeting, Welcome> for Welcoming {
        fn on_message(&mut self, greeting: Greeting) -> Result<Vec<Welcome>, Status> {
            self.seen += 1;
            Ok(vec![Welcome {
                text: format!("hello {} ({}, key {})", greeting.name, self.encoding, self.api_key),
                seen: self.seen,
            }])
        }

        fn on_close(&mut self) -> Result<Vec<Welcome>, Status> {
            Ok(vec![Welcome {
                text: "goodbye".to_string(),
                seen: self.seen,
            }])
        }
    }

    /// A method that refuses a greeting from `refuse`, and that ends a call that closed well with one last message.
    struct Refuser;

    impl Method for Refuser {
        const PATH: &'static str = "/example.Refuser/Refuse";
        type Request = Greeting;
        type Response = Welcome;
        type Call = Refusing;

        fn start(&self, _: &Headers) -> Refusing {
            Refusing
        }
    }

    struct Refusing;

    impl TypedCall<Greeting, Welcome> for Refusing {
        fn on_message(&mut self, greeting: Greeting) -> Result<Vec<Welcome>, Status> {
            if greeting.name == "refuse" {
                Err(Status::invalid_argument("refused"))
            } else {
                Ok(vec![Welcome {
                    text: greeting.name,
                    seen: 0,
                }])
            }
        }

        fn on_close(&mut self) -> Result<Vec<Welcome>, Status> {
            Ok(vec![Welcome {
                text: "closed".to_string(),
                seen: 0,
            }])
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

    /// Calls `path` with `request`, and returns what the listener answered, up to the status that ended the call.
    async fn call(
        client: &mut GrpcClient<Channel>, path: &'static str,
        request: GrpcRequest<impl Stream<Item = Bytes> + Send + 'static>,
    ) -> (Vec<Bytes>, Option<Status>) {
        client.ready().await.unwrap();
        // A call that is refused ends before it opens, so the status is what the call returns.
        let mut replies = match client
            .streaming(request, http::uri::PathAndQuery::from_static(path), RawCodec)
            .await
        {
            Ok(response) => response.into_inner(),
            Err(status) => return (Vec::new(), Some(status)),
        };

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

    fn greetings(names: &[&str]) -> GrpcRequest<impl Stream<Item = Bytes>> {
        GrpcRequest::new(tokio_stream::iter(
            names
                .iter()
                .map(|name| Bytes::from(Greeting { name: name.to_string() }.encode_to_vec()))
                .collect::<Vec<_>>(),
        ))
    }

    fn welcomes(replies: &[Bytes]) -> Vec<Welcome> {
        replies
            .iter()
            .map(|reply| Welcome::decode(reply.clone()).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn answers_a_call_to_a_method_nobody_handles_at_once_even_if_the_stream_stays_open() {
        let (mut client, state) = start(GrpcIntakeState::new()).await;

        // The caller sends a message and keeps its side of the stream open, as a sender that waits for acknowledgements
        // does. `tx` is not dropped until the end, so the call never half-closes.
        let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
        tx.send(Bytes::from_static(b"first")).await.unwrap();
        client.ready().await.unwrap();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.streaming(
                GrpcRequest::new(tokio_stream::wrappers::ReceiverStream::new(rx)),
                http::uri::PathAndQuery::from_static(ANY_METHOD),
                RawCodec,
            ),
        )
        .await
        .expect("no answer while the caller kept its stream open");

        let status = answer.expect_err("a call to a method nobody handles should be refused");
        assert_eq!(status.code(), tonic::Code::Unimplemented);
        // The message says what to do about it.
        assert!(
            status.message().contains(ANY_METHOD) && status.message().contains("methods"),
            "{status}"
        );
        // The call is still seen, with its path and headers, so the log and the dump say what was called.
        let calls = state.dump_requests();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].path, ANY_METHOD);
        assert!(calls[0].messages.is_empty());
        drop(tx);
    }

    #[tokio::test]
    async fn gives_each_path_its_own_method_and_leaves_the_others_unhandled() {
        let state = GrpcIntakeState::new().with_method(Welcomer).with_method(Refuser);
        let (mut client, state) = start(state).await;

        let (welcomed, welcomer) = call(&mut client, Welcomer::PATH, greetings(&["a"])).await;
        let (refused, refuser) = call(&mut client, Refuser::PATH, greetings(&["a"])).await;
        let (_, unhandled) = call(&mut client, OTHER_METHOD, greetings(&["a"])).await;

        // Each path is answered by its own method, and a path that has none is unimplemented.
        assert!(welcomer.is_none() && refuser.is_none());
        assert_eq!(welcomes(&welcomed)[0].text, "hello a (, key )");
        assert_eq!(welcomes(&refused)[0].text, "a");
        assert_eq!(unhandled.unwrap().code(), tonic::Code::Unimplemented);
        // Every call is kept, handled or not.
        assert_eq!(state.dump_requests().len(), 3);
    }

    #[tokio::test]
    async fn ends_the_call_with_the_status_a_method_refuses_with() {
        let state = GrpcIntakeState::new().with_method(Refuser);
        let (mut client, state) = start(state).await;

        let (replies, status) = call(&mut client, Refuser::PATH, greetings(&["ok", "refuse", "never"])).await;

        // A call that was refused does not get the last message of a call that closed well.
        let replies: Vec<_> = welcomes(&replies).into_iter().map(|w| w.text).collect();
        assert_eq!(replies, ["ok"]);
        assert_eq!(status.unwrap().code(), tonic::Code::InvalidArgument);
        // The message that was refused is kept. The one after it was not read.
        assert_eq!(state.dump_requests()[0].messages.len(), 2);
    }

    #[tokio::test]
    async fn sends_the_last_messages_of_a_call_when_the_caller_closes_it() {
        let state = GrpcIntakeState::new().with_method(Refuser);
        let (mut client, _state) = start(state).await;

        let (replies, status) = call(&mut client, Refuser::PATH, greetings(&["one", "two"])).await;

        assert!(status.is_none());
        let replies: Vec<_> = welcomes(&replies).into_iter().map(|w| w.text).collect();
        assert_eq!(replies, ["one", "two", "closed"]);
    }

    #[tokio::test]
    async fn decodes_and_encodes_the_messages_of_a_protobuf_method() {
        let state = GrpcIntakeState::new().with_method(Welcomer);
        let (mut client, state) = start(state).await;

        let mut request = greetings(&["ada", "grace"]);
        request.metadata_mut().insert("dd-api-key", "secret".parse().unwrap());
        request
            .metadata_mut()
            .insert("dd-content-encoding", "zstd".parse().unwrap());
        let (replies, status) = call(&mut client, Welcomer::PATH, request).await;

        assert!(status.is_none());
        let replies = welcomes(&replies);
        let texts: Vec<_> = replies.iter().map(|w| (w.text.as_str(), w.seen)).collect();
        // The call is given the headers, with the credentials already replaced, and its own state.
        assert_eq!(
            texts,
            [
                ("hello ada (zstd, key <redacted>)", 1),
                ("hello grace (zstd, key <redacted>)", 2),
                ("goodbye", 2),
            ]
        );
        // The listener keeps the messages as they arrived, protobuf or not.
        assert_eq!(state.dump_requests()[0].messages.len(), 2);
    }

    #[tokio::test]
    async fn gives_each_call_of_a_protobuf_method_its_own_state() {
        let state = GrpcIntakeState::new().with_method(Welcomer);
        let (client, _state) = start(state).await;

        // Two calls at once, and one after them. A state that was shared would count all of them together.
        let mut first = client.clone();
        let mut second = client.clone();
        let mut third = client;
        let (first, second) = tokio::join!(
            call(&mut first, Welcomer::PATH, greetings(&["a", "b", "c"])),
            call(&mut second, Welcomer::PATH, greetings(&["d", "e"])),
        );
        let third = call(&mut third, Welcomer::PATH, greetings(&["f"])).await;

        let counts = |(replies, _): &(Vec<Bytes>, Option<Status>)| -> Vec<u32> {
            welcomes(replies).iter().map(|w| w.seen).collect()
        };
        assert_eq!(counts(&first), [1, 2, 3, 3]);
        assert_eq!(counts(&second), [1, 2, 2]);
        assert_eq!(counts(&third), [1, 1]);
    }

    #[tokio::test]
    async fn refuses_a_message_that_is_not_the_request_of_a_protobuf_method() {
        let state = GrpcIntakeState::new().with_method(Welcomer);
        let (mut client, state) = start(state).await;

        // A field with a tag that claims 255 bytes follow, and nothing does.
        let (replies, status) = call(&mut client, Welcomer::PATH, messages(&[b"\x0a\xff"])).await;

        assert!(replies.is_empty());
        assert_eq!(status.unwrap().code(), tonic::Code::InvalidArgument);
        // The bytes are kept anyway, so what was sent can still be looked at.
        assert_eq!(state.dump_requests()[0].messages[0].as_ref(), b"\x0a\xff");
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
        let state = GrpcIntakeState::new().with_method(Welcomer).with_method(Refuser);
        let (mut client, state) = start(state).await;

        call(&mut client, Welcomer::PATH, greetings(&["one"])).await;
        call(&mut client, Refuser::PATH, greetings(&["two", "three"])).await;

        let calls = state.dump_requests();
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].path.as_str(), calls[0].messages.len()), (Welcomer::PATH, 1));
        assert_eq!((calls[1].path.as_str(), calls[1].messages.len()), (Refuser::PATH, 2));
    }

    #[tokio::test]
    async fn accepts_a_message_larger_than_the_default_limit() {
        let (mut client, state) = start(GrpcIntakeState::new().with_method(Welcomer)).await;

        // The default limit of tonic is 4 MiB, and a compressed batch of telemetry can be bigger than that. These bytes
        // are not a valid request, so the call ends with an error, but only after the message was read and kept.
        let big = vec![7_u8; 6 * 1024 * 1024];
        let (_, status) = call(&mut client, Welcomer::PATH, messages(&[&big])).await;

        assert_eq!(status.unwrap().code(), tonic::Code::InvalidArgument);
        assert_eq!(state.dump_requests()[0].messages[0].len(), big.len());
    }

    #[tokio::test]
    async fn serves_what_it_saw_over_http() {
        let (mut client, state) = start(GrpcIntakeState::new().with_method(Welcomer)).await;
        call(&mut client, Welcomer::PATH, greetings(&["hello"])).await;

        let response = build_dump_router(state)
            .oneshot(http::Request::get("/grpc/dump_requests").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let calls: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(calls[0]["path"], Welcomer::PATH);
        let message = calls[0]["messages"][0].as_str().unwrap();
        let greeting = Greeting::decode(Bytes::from(STANDARD.decode(message).unwrap())).unwrap();
        assert_eq!(greeting.name, "hello");
    }

    #[tokio::test]
    async fn keeps_the_messages_of_a_compressed_call_as_they_are_once_decompressed() {
        for (encoding, name) in [(CompressionEncoding::Gzip, "gzip"), (CompressionEncoding::Zstd, "zstd")] {
            let (client, state) = start(GrpcIntakeState::new().with_method(Welcomer)).await;
            let mut client = client.send_compressed(encoding);

            // A long name, so that there is something to compress.
            let long = "x".repeat(8192);
            let (replies, status) = call(&mut client, Welcomer::PATH, greetings(&["first", &long])).await;

            // A refused call leaves no record at all, so the record is what shows that the call got in.
            assert!(status.is_none(), "{name}: {status:?}");
            assert_eq!(welcomes(&replies).len(), 3, "{name}");
            let calls = state.dump_requests();
            assert_eq!(calls.len(), 1, "{name}: the compressed call was not recorded");
            assert_eq!(calls[0].headers["grpc-encoding"], name);
            let kept: Vec<Greeting> = calls[0]
                .messages
                .iter()
                .map(|message| Greeting::decode(message.clone()).unwrap())
                .collect();
            let kept: Vec<_> = kept.iter().map(|greeting| greeting.name.as_str()).collect();
            assert_eq!(kept, ["first", long.as_str()], "{name}");
        }
    }

    #[tokio::test]
    async fn decodes_the_messages_of_a_compressed_call() {
        let state = GrpcIntakeState::new().with_method(Welcomer);
        let (client, _state) = start(state).await;
        let mut client = client.send_compressed(CompressionEncoding::Gzip);

        let (replies, status) = call(&mut client, Welcomer::PATH, greetings(&["ada", "grace"])).await;

        assert!(status.is_none());
        let seen: Vec<_> = welcomes(&replies).iter().map(|w| w.seen).collect();
        assert_eq!(seen, [1, 2, 2]);
    }

    #[tokio::test]
    async fn keeps_every_value_of_a_header_that_a_call_sets_more_than_once() {
        let (mut client, state) = start(GrpcIntakeState::new()).await;

        let mut request = messages(&[b"x"]);
        let metadata = request.metadata_mut();
        for value in ["a", "b", "c"] {
            metadata.append("x-many", value.parse().unwrap());
        }
        metadata.insert("x-once", "only".parse().unwrap());
        metadata.append("dd-api-key", "first-secret".parse().unwrap());
        metadata.append("dd-api-key", "second-secret".parse().unwrap());
        call(&mut client, ANY_METHOD, request).await;

        let calls = state.dump_requests();
        // The values are in the order they were sent, joined by commas.
        assert_eq!(calls[0].headers["x-many"], "a,b,c");
        assert_eq!(calls[0].headers["x-once"], "only");
        // A credential that is repeated is still not kept, whichever of its values it is.
        assert_eq!(calls[0].headers["dd-api-key"], "<redacted>");
        let dump = serde_json::to_string(&calls).unwrap();
        assert!(!dump.contains("first-secret") && !dump.contains("second-secret"));
    }
}
