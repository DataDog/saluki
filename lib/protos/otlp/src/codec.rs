//! gRPC codec of the generated OTLP services and clients.
//!
//! The codec encodes as `tonic_prost::ProstCodec` does. It decodes each message with [`DecodeMessage`], so that a
//! message type can choose how it decodes. Logs requests decode with [`crate::decode_utf8_lossy`], and every other
//! message decodes strictly.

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

/// Logs requests replace invalid UTF-8 in their strings, as the HTTP server does, so that one bad string doesn't lose
/// the whole request.
impl DecodeMessage for ExportLogsServiceRequest {
    fn decode_message(buf: impl Buf) -> Result<Self, DecodeError> {
        crate::decode_utf8_lossy(buf)
    }
}

// Every other request and response rejects invalid UTF-8.
decode_strictly!(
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

#[cfg(test)]
mod tests {
    use super::*;

    fn invalid_utf8_in_first_string() -> Vec<u8> {
        // Field 1 of the outer message, holding field 1 of the next one, and so on, ends in two bytes of invalid UTF-8.
        // Each request reads this as a resource whose first string is invalid.
        vec![0x0a, 0x08, 0x0a, 0x06, 0x0a, 0x04, 0x0a, 0x02, 0xe0, 0xa0]
    }

    #[test]
    fn logs_requests_replace_invalid_utf8() {
        let request = ExportLogsServiceRequest::decode_message(invalid_utf8_in_first_string().as_slice()).unwrap();
        let attribute = &request.resource_logs[0].resource.as_ref().unwrap().attributes[0];
        assert_eq!(attribute.key, "\u{fffd}");
    }

    #[test]
    fn other_requests_reject_invalid_utf8() {
        let wire = invalid_utf8_in_first_string();
        assert!(ExportMetricsServiceRequest::decode_message(wire.as_slice()).is_err());
        assert!(ExportTraceServiceRequest::decode_message(wire.as_slice()).is_err());
    }
}
