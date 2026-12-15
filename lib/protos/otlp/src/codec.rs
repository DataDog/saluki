//! gRPC codec of the generated OTLP services and clients.
//!
//! The codec encodes as `tonic_prost::ProstCodec` does. It decodes each message with [`DecodeMessage`], so that a
//! message type can choose how it decodes.

use std::marker::PhantomData;

use bytes::Buf;
use prost::{DecodeError, Message};
use tonic::{
    codec::{Codec, DecodeBuf, Decoder},
    Status,
};
use tonic_prost::ProstEncoder;

use crate::opentelemetry::proto::collector::{
    logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse},
    metrics::v1::{ExportMetricsServiceRequest, ExportMetricsServiceResponse},
    trace::v1::{ExportTraceServiceRequest, ExportTraceServiceResponse},
};

/// A message that the OTLP gRPC codec decodes.
pub(crate) trait DecodeMessage: Sized {
    /// Decodes a message from the payload of a gRPC frame.
    fn decode_message(buf: impl Buf) -> Result<Self, DecodeError>;
}

macro_rules! decode_strictly {
    ($($message:ty),+ $(,)?) => {
        $(
            impl DecodeMessage for $message {
                fn decode_message(buf: impl Buf) -> Result<Self, DecodeError> {
                    Self::decode(buf)
                }
            }
        )+
    };
}

decode_strictly!(
    ExportLogsServiceRequest,
    ExportLogsServiceResponse,
    ExportMetricsServiceRequest,
    ExportMetricsServiceResponse,
    ExportTraceServiceRequest,
    ExportTraceServiceResponse,
);

/// Codec of the generated OTLP services and clients.
pub(crate) struct OtlpCodec<T, U>(PhantomData<(T, U)>);

impl<T, U> Default for OtlpCodec<T, U> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<T, U> Codec for OtlpCodec<T, U>
where
    T: Message + Send + 'static,
    U: DecodeMessage + Send + 'static,
{
    type Encode = T;
    type Decode = U;
    type Encoder = ProstEncoder<T>;
    type Decoder = OtlpDecoder<U>;

    fn encoder(&mut self) -> Self::Encoder {
        ProstEncoder::default()
    }

    fn decoder(&mut self) -> Self::Decoder {
        OtlpDecoder(PhantomData)
    }
}

/// Decoder of [`OtlpCodec`].
pub(crate) struct OtlpDecoder<U>(PhantomData<U>);

impl<U: DecodeMessage> Decoder for OtlpDecoder<U> {
    type Item = U;
    type Error = Status;

    fn decode(&mut self, buf: &mut DecodeBuf<'_>) -> Result<Option<U>, Status> {
        // tonic-prost answers a message that doesn't decode with `Internal`, as the gRPC status code guide asks.
        U::decode_message(buf)
            .map(Some)
            .map_err(|error| Status::internal(error.to_string()))
    }
}
