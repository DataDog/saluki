//! The traits that a gRPC method implements to be served by the mock intake.
//!
//! A method implements [`Method`]: it names the protobuf messages that it receives and answers with, and returns a
//! [`TypedCall`] each time it is called. The call gets each request decoded, and returns the responses it wants to send
//! back, and it needs no code for framing, protobuf, or routing.
//!
//! A call gets its own value, created when the call opens and dropped when it ends. A call that has to remember what
//! earlier messages of its stream said keeps that in itself, and no other call can see it.
//!
//! The listener itself works on bytes, and knows no protocol. [`GrpcMethod`] and [`Call`] are how it sees a method, and
//! every [`Method`] is one, through the implementation at the bottom of this file. They are not for implementing: a
//! method is written at the level of its messages.

// No method is registered in the intake yet: the first one is the decoder of the pipeline this is for. The tests
// register some, and they are what keeps these traits working until then.
#![cfg_attr(not(test), allow(dead_code))]

use std::{collections::BTreeMap, marker::PhantomData};

use bytes::Bytes;
use tonic::Status;

/// The headers of a call, by name, as the intake kept them: the values of credentials are replaced.
pub type Headers = BTreeMap<String, String>;

/// A gRPC method, as the listener sees it: at the level of bytes.
pub(super) trait GrpcMethod: Send + Sync + 'static {
    /// Starts a call: the value that handles the messages of one call, and nothing else.
    fn start_call(&self, headers: &Headers) -> Box<dyn Call>;
}

/// One call to a [`GrpcMethod`], as the listener sees it.
///
/// The listener calls [`on_message`](Call::on_message) for each message of the call, in the order that the messages
/// arrive, and sends the messages it returns back to the caller, in order. That is enough for a unary call, which gets
/// one reply, and for a stream that is acknowledged message by message. When the caller closes its side, the listener
/// calls [`on_close`](Call::on_close), whose messages are the last of the call.
pub(super) trait Call: Send {
    /// Handles one message of the call, and returns the messages to send back for it.
    ///
    /// # Errors
    ///
    /// If the message cannot be handled, the status that ends the call.
    fn on_message(&mut self, message: Bytes) -> Result<Vec<Bytes>, Status>;

    /// Ends the call, and returns the messages to send back as its last.
    ///
    /// # Errors
    ///
    /// If the call cannot end well, the status that ends it.
    fn on_close(&mut self) -> Result<Vec<Bytes>, Status> {
        Ok(Vec::new())
    }
}

/// A gRPC method whose messages are protobuf.
pub trait Method: Send + Sync + 'static {
    /// The path of the method, such as `/package.Service/Method`.
    const PATH: &'static str;

    /// The message that a caller sends.
    type Request: prost::Message + Default;

    /// The message that the method answers with.
    type Response: prost::Message;

    /// The state of one call.
    type Call: TypedCall<Self::Request, Self::Response> + 'static;

    /// Starts a call, with the state it begins with.
    fn start(&self, headers: &Headers) -> Self::Call;
}

/// One call to a [`Method`], at the level of protobuf messages.
pub trait TypedCall<Request, Response>: Send {
    /// Handles one message of the call, and returns the messages to send back for it.
    ///
    /// # Errors
    ///
    /// If the message cannot be handled, the status that ends the call.
    fn on_message(&mut self, request: Request) -> Result<Vec<Response>, Status>;

    /// Ends the call, and returns the messages to send back as its last.
    ///
    /// # Errors
    ///
    /// If the call cannot end well, the status that ends it.
    fn on_close(&mut self) -> Result<Vec<Response>, Status> {
        Ok(Vec::new())
    }
}

impl<M: Method> GrpcMethod for M {
    fn start_call(&self, headers: &Headers) -> Box<dyn Call> {
        Box::new(Decoding {
            call: self.start(headers),
            messages: PhantomData::<fn(M::Request) -> M::Response>,
        })
    }
}

/// A [`Call`] that decodes each message into the request of a [`TypedCall`], and encodes what it answers.
struct Decoding<Request, Response, C> {
    call: C,
    messages: PhantomData<fn(Request) -> Response>,
}

impl<Request, Response, C> Call for Decoding<Request, Response, C>
where
    Request: prost::Message + Default,
    Response: prost::Message,
    C: TypedCall<Request, Response>,
{
    fn on_message(&mut self, message: Bytes) -> Result<Vec<Bytes>, Status> {
        let request = Request::decode(message)
            .map_err(|e| Status::invalid_argument(format!("The message is not a valid request: {e}.")))?;
        self.call.on_message(request).map(encode_all)
    }

    fn on_close(&mut self) -> Result<Vec<Bytes>, Status> {
        self.call.on_close().map(encode_all)
    }
}

fn encode_all<Response: prost::Message>(responses: Vec<Response>) -> Vec<Bytes> {
    responses
        .into_iter()
        .map(|response| Bytes::from(response.encode_to_vec()))
        .collect()
}
