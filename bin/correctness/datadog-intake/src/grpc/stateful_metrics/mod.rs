//! The stateful metrics protocol: a stream that sends metrics in batches, and states each string once.
//!
//! A client opens one call to `StatefulStream` and keeps it open. It sends batches in order, and the intake answers
//! each with an acknowledgement that names the batch, also in order. What a batch holds is read by [`decode`], against
//! what the earlier batches of the same call defined, and the metrics that it gives are kept where the intake keeps
//! the ones that arrive over HTTP, so `/metrics/dump` shows them the same way.
//!
//! A batch that cannot be read ends the call with `INVALID_ARGUMENT`, as the protocol says, and so does a batch whose
//! id does not come after the one before it. A client has to open a new call, and send what the new call needs again.
//!
//! The headers of the call say how to read it: `dd-content-encoding` is how the batches are compressed, which is
//! zstd when it is missing, and `dd-state-request-bytes` is how much memory the client asks the intake to use for
//! the definitions of the stream. The intake never gives more than the protocol allows, so a client cannot ask for
//! more, only for less.

pub mod decode;

/// The messages of the protocol, which are generated from `proto/datadog/stateful/stateful_metrics.proto` by the
/// `build.rs` of the intake. That file is a copy of the wire definition of Foldspace: see its header.
#[allow(missing_docs)]
mod proto {
    include!(concat!(env!("OUT_DIR"), "/datadog.intake.stateful.rs"));
}

#[cfg(test)]
mod tests;

use tonic::Status;

use self::decode::{DecodeError, Encoding, StreamDecoder, MAX_BATCH_BYTES, MAX_STATE_BYTES};
use self::proto::{batch_status::Status as BatchState, BatchStatus, StatefulBatch};
use super::{
    method::{Headers, Method, TypedCall},
    protocols::Stores,
    GrpcIntakeState,
};
use crate::app::MetricsState;

/// The path of the method that carries a stream, as it is on the wire.
pub const STATEFUL_STREAM_PATH: &str = "/datadog.intake.stateful.StatefulIntake/StatefulStream";

/// Turns the protocol on: the intake answers calls to its method, and keeps the metrics in the metrics store.
pub fn register(state: GrpcIntakeState, stores: &Stores) -> GrpcIntakeState {
    state.with_method(StatefulMetrics {
        metrics: stores.metrics.clone(),
    })
}

/// The stateful metrics method.
pub struct StatefulMetrics {
    metrics: MetricsState,
}

impl Method for StatefulMetrics {
    const PATH: &'static str = STATEFUL_STREAM_PATH;
    type Request = StatefulBatch;
    type Response = BatchStatus;
    type Call = StatefulStream;

    fn start(&self, headers: &Headers) -> StatefulStream {
        StatefulStream::new(self.metrics.clone(), headers)
    }
}

/// One call to `StatefulStream`: what the stream has defined, and where it is.
pub struct StatefulStream {
    metrics: MetricsState,
    headers: Headers,
    /// How the batches are compressed, or why the call cannot be read, which the first batch is answered with.
    encoding: Result<Encoding, DecodeError>,
    decoder: StreamDecoder,
    /// The id of the last batch that was read.
    last_batch_id: Option<u32>,
}

impl StatefulStream {
    fn new(metrics: MetricsState, headers: &Headers) -> Self {
        let encoding = Encoding::from_header(headers.get("dd-content-encoding").map(String::as_str));
        let max_state = headers
            .get("dd-state-request-bytes")
            .and_then(|value| value.trim().parse::<usize>().ok())
            .map_or(MAX_STATE_BYTES, |requested| requested.min(MAX_STATE_BYTES));

        Self {
            metrics,
            headers: headers.clone(),
            encoding,
            decoder: StreamDecoder::with_limits(max_state, MAX_BATCH_BYTES),
            last_batch_id: None,
        }
    }
}

impl TypedCall<StatefulBatch, BatchStatus> for StatefulStream {
    fn on_message(&mut self, batch: StatefulBatch) -> Result<Vec<BatchStatus>, Status> {
        let invalid = |error: DecodeError| Status::invalid_argument(format!("Batch {}: {error}", batch.batch_id));

        let encoding = self.encoding.clone().map_err(invalid)?;
        if let Some(last) = self.last_batch_id {
            if batch.batch_id <= last {
                return Err(Status::invalid_argument(format!(
                    "Batch {} does not come after batch {last}: the ids of a stream increase.",
                    batch.batch_id
                )));
            }
        }

        let decoded = self.decoder.decode_batch(&batch.data, encoding).map_err(invalid)?;
        // Batch 0 is a snapshot of what the client had defined, so that a new stream can pick up where an old one was.
        // It has definitions and no series, because there is nothing for a series in it to be before it.
        if batch.batch_id == 0 && decoded.has_series_batch {
            return Err(Status::invalid_argument(
                "Batch 0 is a snapshot of definitions, and it has series.",
            ));
        }
        self.last_batch_id = Some(batch.batch_id);

        if !decoded.metrics.is_empty() {
            self.metrics
                .merge_grpc_metrics(STATEFUL_STREAM_PATH, &self.headers, decoded.metrics);
        }
        Ok(vec![BatchStatus {
            batch_id: batch.batch_id,
            status: BatchState::Ok as i32,
        }])
    }
}
