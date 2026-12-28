//! Lossy decoding of strings that hold invalid UTF-8.
//!
//! Protobuf `string` fields must hold valid UTF-8, but some OTLP clients send invalid UTF-8 anyway. The OTLP
//! specification asks decoders to replace it with U+FFFD, and the Datadog Agent accepts it.

use bytes::Buf;
use prost::{
    encoding::{decode_key, DecodeContext},
    DecodeError, Message,
};

/// Decodes a message, and replaces each invalid UTF-8 sequence in its strings with U+FFFD.
///
/// The replacement is that of `String::from_utf8_lossy`: one U+FFFD for each maximal ill-formed subsequence, as the
/// Unicode standard recommends. The Datadog Agent decodes OTLP with the Go code of the OpenTelemetry Collector, which
/// keeps the raw bytes. Its JSON encoder later writes one U+FFFD for each invalid byte. The two agree on a lone invalid
/// byte, and differ on a truncated multi-byte character. Invalid UTF-8 is a client bug, so delivery is enough.
///
/// Bytes fields stay as they are. Everything else decodes as `Message::decode` decodes it. A valid string costs the
/// same to decode, and an invalid one costs a second pass and a new allocation for its replacement.
///
/// # Errors
///
/// Returns an error if the buffer doesn't hold a valid message, apart from invalid UTF-8 in strings.
pub fn decode_utf8_lossy<M: Message + Default>(mut buf: impl Buf) -> Result<M, DecodeError> {
    let mut message = M::default();
    let ctx = DecodeContext::default().with_utf8_lossy();
    while buf.has_remaining() {
        let (tag, wire_type) = decode_key(&mut buf)?;
        message.merge_field(tag, wire_type, &mut buf, ctx.clone())?;
    }
    Ok(message)
}

#[cfg(test)]
mod tests;
