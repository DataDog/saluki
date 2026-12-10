//! The stateful metrics protocol: a stream that sends metrics in batches, and states each string once.
//!
//! A client opens one call to `StatefulStream` and keeps it open. It sends batches in order, and the intake answers
//! each with an acknowledgement that names the batch, also in order. A batch whose id does not come after the one
//! before it ends the call with `INVALID_ARGUMENT`, as the protocol says, and the client has to open a new call and send
//! what the new call needs again.
//!
//! This module knows the envelope of a batch, which is its id and its `data`, and nothing of what is in `data`. That is
//! the work of a [`BatchDecoder`], which the module is given a factory of, and which turns the batch into the metrics
//! that it holds. The intake keeps those where it keeps the ones that arrive over HTTP, so `/metrics/dump` shows them
//! the same way, and `/metrics/dump_requests` lists each batch that held some as a request to the method.
//!
//! # The decoder
//!
//! The decoder is a seam. A decoder has to read what the Foldspace client writes, and that format, with its
//! compression and its dictionaries, is not here: the Foldspace library that has it is in a private repository, and a
//! dependency on a private repository stops every CI job that builds this workspace. So the protocol registered here
//! uses [`AcknowledgeOnly`], which reads nothing and keeps nothing. A real decoder is written where the library can be
//! used, and gives its factory to [`StatefulMetrics::new`].
//!
//! [`BatchDecoder::decode_batch`] has the shape of the decoder of Foldspace's server library, which is
//! `decode_batch(&mut self, &StatefulBatch, ContentEncoding)`, with the encoding fixed when the decoder is made. The
//! decoder of a call is made once, when the call opens, by the [`DecoderFactory`], which is given the headers of the
//! call. Two of them say how to read it, and are the ones that Agent Data Plane's stateful transport sets, with
//! `dd-api-key`, whose value is not kept:
//!
//! - `dd-content-encoding` is how the batches are compressed: zstd when it is missing, or gzip or identity.
//! - `dd-state-request-bytes` is how much memory the client asks the intake to use for the definitions of the stream.
//!   The protocol allows at most 5 MiB, so a client can ask for less and not for more.
//!
//! What a decoder returns is what the HTTP routes keep: [`Metric`](stele::Metric)s, with the name, the tags and the
//! points that the series has. A decoder makes them the way that the parsers of the other wire formats of `stele` do,
//! and the way that the conversion of the Agent Data Plane sender is undone: the host of a series, which the sender
//! writes as a resource, is among the tags as `host:<name>`, and the other resources are not kept. The decoder has the
//! definitions of the stream, which the earlier batches of the call gave it, so it is the decoder that holds the state
//! of the call, and the call holds nothing but the decoder and the id of the last batch.

#[cfg(test)]
mod tests;

/// The messages of the envelope, which are generated from `proto/datadog/stateful/stateful_envelope.proto` by the
/// `build.rs` of the intake. That file is a copy of part of the wire definition of Foldspace: see its header.
#[allow(missing_docs)]
mod proto {
    include!(concat!(env!("OUT_DIR"), "/datadog.intake.stateful.rs"));
}

use std::{fmt, sync::Arc};

use stele::Metric;
use tonic::Status;

pub use self::proto::StatefulBatch;
use self::proto::{batch_status::Status as BatchState, BatchStatus};
use super::{
    method::{Headers, Method, TypedCall},
    protocols::Stores,
    GrpcIntakeState,
};
use crate::app::MetricsState;

/// The path of the method that carries a stream, as it is on the wire.
pub const STATEFUL_STREAM_PATH: &str = "/datadog.intake.stateful.StatefulIntake/StatefulStream";

/// Why a batch could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodeError {
    message: String,
}

// Only a decoder makes one, and the one that is registered here never fails: the tests are where they are made.
#[cfg_attr(not(test), allow(dead_code))]
impl DecodeError {
    /// Makes an error that says what is wrong with the batch. The call that it ends says it to the client.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DecodeError {}

/// Reads the batches of one call, and gives back the metrics that each holds.
///
/// A decoder is made for a call and lives as long as the call does, so what the batches define for the batches after
/// them is kept in the decoder. It is given each batch once, in the order that they arrive, with ids that increase.
pub trait BatchDecoder: Send {
    /// Reads one batch, and returns the metrics that it holds, which may be none.
    ///
    /// # Errors
    ///
    /// If the batch cannot be read, an error that says why. It ends the call with `INVALID_ARGUMENT`, and what the call
    /// read before stays in the metrics store.
    fn decode_batch(&mut self, batch: &StatefulBatch) -> Result<Vec<Metric>, DecodeError>;
}

/// Makes the decoder of a call, from the headers of the call, which have the credentials replaced.
///
/// It is called once for each call, when the call opens, and before the first batch.
pub type DecoderFactory = Arc<dyn Fn(&Headers) -> Box<dyn BatchDecoder> + Send + Sync>;

/// The decoder that reads nothing. It is what the protocol is registered with here, so the intake acknowledges the
/// batches of a stream and keeps none of what they hold.
pub struct AcknowledgeOnly;

impl BatchDecoder for AcknowledgeOnly {
    fn decode_batch(&mut self, _: &StatefulBatch) -> Result<Vec<Metric>, DecodeError> {
        Ok(Vec::new())
    }
}

/// A factory of [`AcknowledgeOnly`] decoders.
pub fn acknowledge_only() -> DecoderFactory {
    Arc::new(|_| Box::new(AcknowledgeOnly))
}

/// Turns the protocol on: the intake answers calls to its method, and keeps the metrics in the metrics store.
pub fn register(state: GrpcIntakeState, stores: &Stores) -> GrpcIntakeState {
    state.with_method(StatefulMetrics::new(stores.metrics.clone(), acknowledge_only()))
}

/// The stateful metrics method.
pub struct StatefulMetrics {
    metrics: MetricsState,
    decoders: DecoderFactory,
}

impl StatefulMetrics {
    /// Makes the method, which keeps what the decoders give in `metrics`.
    pub fn new(metrics: MetricsState, decoders: DecoderFactory) -> Self {
        Self { metrics, decoders }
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

/// One call to `StatefulStream`: its decoder, and where it is.
pub struct StatefulStream {
    metrics: MetricsState,
    headers: Headers,
    decoder: Box<dyn BatchDecoder>,
    /// The id of the last batch that was read.
    last_batch_id: Option<u32>,
}

impl TypedCall<StatefulBatch, BatchStatus> for StatefulStream {
    fn on_message(&mut self, batch: StatefulBatch) -> Result<Vec<BatchStatus>, Status> {
        // Any id may open a call, and each one after it has to be higher: that is what makes the acknowledgements, which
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
            .map_err(|error| Status::invalid_argument(format!("Batch {}: {error}", batch.batch_id)))?;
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
