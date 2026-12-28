#![allow(dead_code)]

use std::{collections::VecDeque, io, slice};

use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Uri};
use saluki_common::buf::{ChunkedBytesBuffer, FrozenChunkedBytesBuffer};
use saluki_io::compression::*;
use snafu::{ResultExt, Snafu};
use tokio::io::AsyncWriteExt as _;
use tracing::{debug, error, trace};

const SCRATCH_BUF_CAPACITY: usize = 8192;

/// A request that a flush built, with the counts of what it holds.
pub struct FlushedRequest {
    /// The number of inputs in the request.
    pub inputs: usize,

    /// The number of data points in the request.
    pub data_points: usize,

    /// The size of the request payload before compression, in bytes.
    pub uncompressed_len: usize,

    /// The request itself.
    pub request: Request<FrozenChunkedBytesBuffer>,
}

/// A flushed request, or the error in its place.
pub type FlushResult<E> = Result<FlushedRequest, RequestBuilderError<E>>;

/// Encodes input events for a specific intake endpoint.
pub trait EndpointEncoder: std::fmt::Debug {
    /// The type of input events that this encoder can handle.
    type Input: std::fmt::Debug;

    /// The error type returned during encoding.
    type EncodeError: std::error::Error + 'static;

    /// Returns the name of the encoder.
    fn encoder_name() -> &'static str;

    /// Returns the maximum size of the compressed payload in bytes.
    fn compressed_size_limit(&self) -> usize;

    /// Returns the maximum size of the uncompressed payload in bytes.
    fn uncompressed_size_limit(&self) -> usize;

    /// Returns the number of metric data points represented by an input.
    fn input_data_point_count(&self, _input: &Self::Input) -> usize {
        0
    }

    /// Returns `true` if the given input is valid for this encoder.
    ///
    /// This method has a default implementation that always returns `true`, but can be overridden by specific encoders
    /// to perform additional validation.
    fn is_valid_input(&self, _input: &Self::Input) -> bool {
        // By default, we assume all inputs are valid.
        true
    }

    /// Returns the prefix that should be written at the start of every new payload.
    fn get_payload_prefix(&self) -> Option<&'static [u8]> {
        None
    }

    /// Returns the suffix that should be written at the end of every payload.
    fn get_payload_suffix(&self) -> Option<&'static [u8]> {
        None
    }

    /// Returns the separate to insert between inputs in the payload.
    ///
    /// Only used when more than one input has been encoded in the current payload.
    fn get_input_separator(&self) -> Option<&'static [u8]> {
        None
    }

    /// Encodes the given input and writes it to the given buffer.
    ///
    /// Implementations MUST NOT clear the buffer before writing to it, as additional data may already be present in the
    /// buffer to satisfy the encoding requirements of the endpoint, such as any configured prefix or input separator.
    ///
    /// # Errors
    ///
    /// If the input can't otherwise be encoded for any reason, an error will be returned.
    fn encode(&mut self, input: &Self::Input, buffer: &mut Vec<u8>) -> Result<(), Self::EncodeError>;

    /// Encodes a group of the leading `inputs` as one unit, writes it to the given buffer, and returns the number of
    /// inputs in the group.
    ///
    /// An encoder overrides this method when consecutive inputs can share data in the payload, such as a string table.
    /// The caller gives at least one input, and a group holds at least one input. The request builder writes a group to
    /// one payload, so a group that is small next to the size limits keeps the payloads full.
    ///
    /// The rules of [`encode`][Self::encode] for the buffer apply here too. Defaults to a group of one input.
    ///
    /// # Errors
    ///
    /// If an input of the group can't be encoded for any reason, an error is returned.
    fn encode_group(&mut self, inputs: &[Self::Input], buffer: &mut Vec<u8>) -> Result<usize, Self::EncodeError> {
        self.encode(&inputs[0], buffer)?;
        Ok(1)
    }

    /// Returns the URI of the endpoint that this encoder is associated with.
    fn endpoint_uri(&self) -> Uri;

    /// Returns the HTTP method used for the endpoint.
    fn endpoint_method(&self) -> Method;

    /// Returns the content type of the payload.
    ///
    /// This should be the corresponding MIME type for the encoded form of input events.
    fn content_type(&self) -> HeaderValue;

    /// Returns any additional HTTP headers to include with each request.
    ///
    /// Defaults to no additional headers. Override to add encoder-specific headers.
    fn additional_headers(&self) -> &[(HeaderName, HeaderValue)] {
        &[]
    }

    /// Adds HTTP headers that depend on the inputs of a request, given the inputs in the order they were encoded.
    ///
    /// Called once for every request, including each request that a split produces, with exactly the inputs that the
    /// request holds. Defaults to adding no headers.
    fn add_input_headers(&self, _inputs: &[Self::Input], _headers: &mut HeaderMap) {}
}

// Request builder errors.
#[derive(Debug, Snafu)]
#[snafu(context(suffix(false)))]
pub enum RequestBuilderError<E>
where
    E: EndpointEncoder,
{
    #[snafu(display(
        "uncompressed size limit is lower ({} bytes) than minimum payload size ({} bytes) ({} byte(s) for prefix, {} byte(s) for suffix)",
        uncompressed_size_limit,
        prefix_len + suffix_len + 1,
        prefix_len,
        suffix_len,
    ))]
    UncompressedSizeLimitTooLow {
        uncompressed_size_limit: usize,
        prefix_len: usize,
        suffix_len: usize,
    },
    #[snafu(display(
        "input would exceed uncompressed size limit ({} bytes > {} bytes)",
        encoded_len,
        uncompressed_len_limit
    ))]
    InputExceedsUncompressedLimit {
        encoded_len: usize,
        uncompressed_len_limit: usize,
    },
    #[snafu(display("input was invalid for request builder: {:?}'", input))]
    InvalidInput { input: E::Input },
    #[snafu(display(
        "input data point count ({}) exceeds per-payload data point limit ({})",
        data_point_count,
        data_point_limit
    ))]
    InputExceedsDataPointLimit {
        data_point_count: usize,
        data_point_limit: usize,
    },
    #[snafu(display("failed to encode/write payload: {}", source))]
    FailedToEncode { source: E::EncodeError },
    #[snafu(display(
        "request payload was too large after compressing ({} > {})",
        compressed_size_bytes,
        compressed_limit_bytes
    ))]
    PayloadTooLarge {
        compressed_size_bytes: usize,
        compressed_limit_bytes: usize,
    },
    #[snafu(display("failed to write/compress payload: {}", source))]
    Io { source: io::Error },
    #[snafu(display("error when building API endpoint/request: {}", source))]
    Http { source: http::Error },
}

impl<E> RequestBuilderError<E>
where
    E: EndpointEncoder,
{
    /// Returns `true` if the error is recoverable, allowing the request builder to continue to be used.
    ///
    /// The recoverable errors are `PayloadTooLarge` and `InputExceedsUncompressedLimit`. The builder drops the input that
    /// is too large, and leaves its state consistent. Other errors, including `InputExceedsDataPointLimit`, are not
    /// recoverable.
    pub fn is_recoverable(&self) -> bool {
        match self {
            Self::PayloadTooLarge { .. } | Self::InputExceedsUncompressedLimit { .. } => true,

            // Encoder _failures_, or I/O errors, or misconfigurations, are either static (trying again won't help)
            // or they are related to ending up in an inconsistent state that we cannot reason about and automatically
            // recover from.
            _ => false,
        }
    }
}

/// Framing written to the payload before an input.
#[derive(Clone, Copy)]
enum InputFraming {
    /// The payload prefix, written before the first input.
    Prefix(&'static [u8]),

    /// The input separator, written before every input after the first.
    Separator(&'static [u8]),
}

impl InputFraming {
    fn bytes(self) -> &'static [u8] {
        match self {
            Self::Prefix(prefix) => prefix,
            Self::Separator(separator) => separator,
        }
    }

    /// Returns `true` if the framing counts towards `RequestBuilder::uncompressed_len`.
    ///
    /// The payload prefix doesn't: it's accounted for up front, along with the payload suffix, through
    /// `RequestBuilder::uncompressed_len_prefix_suffix`.
    const fn counts_towards_uncompressed_len(self) -> bool {
        matches!(self, Self::Separator(_))
    }
}

/// Generic builder for creating HTTP requests with payloads consisting of encoded and compressed input events.
pub struct RequestBuilder<E>
where
    E: EndpointEncoder,
{
    encoder: E,
    scratch_buf: Vec<u8>,
    /// The number of inputs in the group that `scratch_buf` holds.
    scratch_inputs: usize,
    buffer_chunk_size: usize,
    compression_scheme: CompressionScheme,
    compressor: Compressor<ChunkedBytesBuffer>,
    compression_estimator: CompressionEstimator,
    uncompressed_len: usize,
    uncompressed_len_prefix_suffix: usize,
    compressed_len_limit: usize,
    uncompressed_len_limit: usize,
    max_inputs_per_payload: usize,
    max_data_points_per_payload: usize,
    encoded_data_points: usize,
    encoded_inputs: Vec<E::Input>,
}

impl<E> RequestBuilder<E>
where
    E: EndpointEncoder,
{
    /// Creates a new `RequestBuilder` with the given encoder and compression scheme.
    ///
    /// The encoder will be used to encode input events as well as help construct the resulting HTTP requests.
    pub async fn new(
        encoder: E, compression_scheme: CompressionScheme, buffer_chunk_size: usize,
    ) -> Result<Self, RequestBuilderError<E>> {
        let compressed_len_limit = encoder.compressed_size_limit();
        let uncompressed_len_limit = encoder.uncompressed_size_limit();

        let uncompressed_len_prefix_suffix = Self::validate_uncompressed_len_limit(&encoder, uncompressed_len_limit)?;

        let compressor = create_compressor(compression_scheme, buffer_chunk_size);
        Ok(Self {
            encoder,
            scratch_buf: Vec::with_capacity(SCRATCH_BUF_CAPACITY),
            scratch_inputs: 0,
            buffer_chunk_size,
            compression_scheme,
            compressor,
            compression_estimator: CompressionEstimator::default(),
            uncompressed_len: 0,
            uncompressed_len_prefix_suffix,
            compressed_len_limit,
            uncompressed_len_limit,
            max_inputs_per_payload: usize::MAX,
            max_data_points_per_payload: usize::MAX,
            encoded_data_points: 0,
            encoded_inputs: Vec::new(),
        })
    }

    /// Returns the number of inputs encoded into the current payload that haven't been flushed yet.
    pub fn pending_inputs(&self) -> usize {
        self.encoded_inputs.len()
    }

    /// Sets the maximum number of inputs that can be encoded in a single payload.
    pub fn with_max_inputs_per_payload(&mut self, max_inputs_per_payload: usize) -> &mut Self {
        self.max_inputs_per_payload = max_inputs_per_payload;
        self
    }

    /// Sets the maximum number of data points that can be encoded in a single payload.
    ///
    /// When an input would cause the cumulative data point count across all inputs in the current payload to exceed this
    /// limit, encoding returns the input to the caller so they can flush the current payload first.
    pub fn with_max_data_points_per_payload(&mut self, max_data_points_per_payload: usize) -> &mut Self {
        self.max_data_points_per_payload = max_data_points_per_payload;
        self
    }

    /// Configures custom (un)compressed length limits for the request builder.
    ///
    /// # Errors
    ///
    /// Returns an error when the uncompressed size limit is too small to contain the endpoint framing and at least one
    /// byte of input data.
    pub fn with_len_limits(
        &mut self, uncompressed_len_limit: usize, compressed_len_limit: usize,
    ) -> Result<&mut Self, RequestBuilderError<E>> {
        Self::validate_uncompressed_len_limit(&self.encoder, uncompressed_len_limit)?;
        self.uncompressed_len_limit = uncompressed_len_limit;
        self.compressed_len_limit = compressed_len_limit;
        Ok(self)
    }

    /// Configures custom (un)compressed length limits for the request builder.
    ///
    /// Used specifically for testing purposes.
    #[cfg(test)]
    fn set_custom_len_limits(&mut self, uncompressed_len_limit: usize, compressed_len_limit: usize) {
        self.uncompressed_len_limit = uncompressed_len_limit;
        self.compressed_len_limit = compressed_len_limit;
    }

    /// Returns a reference to the encoder used by the request builder.
    pub const fn encoder(&self) -> &E {
        &self.encoder
    }

    /// Returns a mutable reference to the encoder used by the request builder.
    pub fn encoder_mut(&mut self) -> &mut E {
        &mut self.encoder
    }

    fn validate_uncompressed_len_limit(
        encoder: &E, uncompressed_len_limit: usize,
    ) -> Result<usize, RequestBuilderError<E>> {
        // Make sure the uncompressed size limit is large enough to accommodate the prefix and suffix and an additional
        // byte: this is the smallest possible valid payload that could conceivably be written, and so we have to be
        // able to at least fit that.
        let prefix_len = encoder.get_payload_prefix().map_or(0, |p| p.len());
        let suffix_len = encoder.get_payload_suffix().map_or(0, |s| s.len());
        let uncompressed_len_prefix_suffix = prefix_len + suffix_len;
        if uncompressed_len_limit < uncompressed_len_prefix_suffix + 1 {
            return Err(RequestBuilderError::UncompressedSizeLimitTooLow {
                uncompressed_size_limit: uncompressed_len_limit,
                prefix_len,
                suffix_len,
            });
        }

        Ok(uncompressed_len_prefix_suffix)
    }

    fn uncompressed_len(&self) -> usize {
        // We specifically track the payload prefix/suffix length separately from the uncompressed length, so that we
        // can account for it when encoding: we wouldn't have written the suffix yet, but we must account for the suffix
        // to know if the finalized payload will have an uncompressed size that exceeds the limit or not.
        self.uncompressed_len + self.uncompressed_len_prefix_suffix
    }

    /// Returns the framing that must be written before the next input, if any.
    fn next_input_framing(&self) -> Option<InputFraming> {
        if self.uncompressed_len == 0 {
            self.encoder.get_payload_prefix().map(InputFraming::Prefix)
        } else {
            self.encoder.get_input_separator().map(InputFraming::Separator)
        }
    }

    /// Returns the uncompressed length of the finished payload after writing `framing` and then an encoded input of
    /// `encoded_len` bytes.
    fn uncompressed_len_with(&self, framing: Option<InputFraming>, encoded_len: usize) -> usize {
        // `self.uncompressed_len()` already includes the payload prefix and suffix, whether or not they've been written
        // yet, so that we know the uncompressed length of the finalized payload. Only an input separator adds to it.
        let counted_framing_len = framing
            .filter(|framing| framing.counts_towards_uncompressed_len())
            .map_or(0, |framing| framing.bytes().len());
        self.uncompressed_len() + counted_framing_len + encoded_len
    }

    /// Returns `true` if writing `framing` and then an encoded input of `encoded_len` bytes would take the current
    /// request payload over the uncompressed size limit, or is likely to take it over the compressed size limit.
    fn would_exceed_limits(&self, framing: Option<InputFraming>, encoded_len: usize) -> bool {
        let would_exceed_uncompressed_limit =
            self.uncompressed_len_with(framing, encoded_len) > self.uncompressed_len_limit;

        // The compression estimator only knows about bytes that have actually been written to the compressor, so it has
        // to be told about all of the framing, including the payload prefix.
        let framing_len = framing.map_or(0, |framing| framing.bytes().len());
        let likely_exceeds_compressed_limit = self
            .compression_estimator
            .would_write_exceed_threshold(framing_len + encoded_len, self.compressed_len_limit);

        would_exceed_uncompressed_limit || likely_exceeds_compressed_limit
    }

    /// Writes framing, such as the payload prefix, an input separator, or the payload suffix, to the compressor.
    ///
    /// If `update_uncompressed_len` is `true`, the uncompressed length will be updated to reflect the size of the data
    /// written.
    async fn write_framing(&mut self, framing: &'static [u8], update_uncompressed_len: bool) -> Result<(), io::Error> {
        self.compressor.write_all(framing).await?;
        self.compression_estimator.track_write(&self.compressor, framing.len());

        if update_uncompressed_len {
            self.uncompressed_len += framing.len();
        }

        Ok(())
    }

    /// Flushes the scratch buffer to the compressor, updating the uncompressed length to reflect the size of the data
    /// written.
    async fn flush_scratch_buffer(&mut self) -> Result<(), io::Error> {
        let buf = self.scratch_buf.as_slice();
        self.compressor.write_all(buf).await?;
        self.compression_estimator.track_write(&self.compressor, buf.len());
        self.uncompressed_len += buf.len();

        Ok(())
    }

    /// Takes the compressor holding the current request payload, and resets the payload state so that encoding can
    /// start a new payload.
    fn take_payload_compressor(&mut self) -> Compressor<ChunkedBytesBuffer> {
        self.uncompressed_len = 0;
        self.compression_estimator.reset();

        let new_compressor = create_compressor(self.compression_scheme, self.buffer_chunk_size);
        std::mem::replace(&mut self.compressor, new_compressor)
    }

    /// Attempts to encode the input event and write it to the current request payload.
    ///
    /// If the input event can't be encoded due to size constraints, `Ok(Some(input))` will be returned, and the caller
    /// must call `flush` before attempting to encode the same input event again. Otherwise, `Ok(None)` is returned.
    ///
    /// # Errors
    ///
    /// If the given input isn't valid for the configured encoder, or if there is an error during compression of the
    /// encoded input, an error will be returned.
    pub async fn encode(&mut self, input: E::Input) -> Result<Option<E::Input>, RequestBuilderError<E>> {
        // Check if the input is valid for this encoder.
        if !self.encoder.is_valid_input(&input) {
            return Err(RequestBuilderError::InvalidInput { input });
        }

        let input_data_point_count = self.encoder.input_data_point_count(&input);

        // If this input alone exceeds the data point limit, it can never fit in any payload: return an error
        // immediately rather than signaling a flush (which would loop forever on an empty buffer).
        if input_data_point_count > self.max_data_points_per_payload {
            return Err(RequestBuilderError::InputExceedsDataPointLimit {
                data_point_count: input_data_point_count,
                data_point_limit: self.max_data_points_per_payload,
            });
        }

        // Make sure we haven't hit the maximum number of inputs per payload.
        if self.encoded_inputs.len() >= self.max_inputs_per_payload {
            trace!("Maximum number of inputs per payload reached.");
            return Ok(Some(input));
        }

        // Make sure adding this input's data points wouldn't exceed the per-payload data point limit. We allow the
        // first input through above only if it fits by itself, so this branch only signals a normal flush boundary
        // for a non-empty payload.
        if self.encoded_data_points > 0
            && self.encoded_data_points.saturating_add(input_data_point_count) > self.max_data_points_per_payload
        {
            trace!("Maximum data points per payload reached.");
            return Ok(Some(input));
        }

        // Try encoding the input.
        //
        // If the input can't fit into the current request payload based on the uncompressed size limit, or isn't likely
        // to fit, `false` is returned, which signals us to give the input back to the caller so they can flush the
        // current payload and then try again.
        //
        // Otherwise, we wrote the encoded input successfully so we'll hold on to that input for now in case we need to
        // split the payload later.
        if self.encode_inner(slice::from_ref(&input)).await? {
            self.encoded_data_points += input_data_point_count;
            self.encoded_inputs.push(input);
            Ok(None)
        } else {
            Ok(Some(input))
        }
    }

    /// Attempts to encode a group of the leading `inputs` and write it to the current request payload.
    ///
    /// The encoder chooses how many inputs a group holds, as [`EndpointEncoder::encode_group`] describes. The inputs of
    /// the group move from the front of `inputs` to the request builder, and are returned. If the group can't be encoded
    /// due to size constraints, an empty slice is returned, `inputs` doesn't change, and the caller must call `flush`
    /// before attempting to encode the same inputs again.
    ///
    /// If a group doesn't fit in an empty payload, or fails to encode, this method tries smaller groups. The caller can
    /// thus drop one input when an input doesn't fit in an empty payload, and keep the other inputs.
    ///
    /// Unlike `encode`, this method doesn't validate the inputs, and it doesn't apply the data point limit.
    ///
    /// # Errors
    ///
    /// If the first input can't be encoded by itself, or if there is an error during compression, an error is returned.
    /// The first input is removed from `inputs`, so that the caller can continue with the next one.
    pub async fn encode_group(
        &mut self, inputs: &mut VecDeque<E::Input>,
    ) -> Result<&[E::Input], RequestBuilderError<E>> {
        debug_assert_eq!(
            self.max_data_points_per_payload,
            usize::MAX,
            "groups don't support a data point limit"
        );

        let encoded = self.encoded_inputs.len();
        let mut max_len = inputs.len().min(self.max_inputs_per_payload.saturating_sub(encoded));
        while max_len > 0 {
            let result = self.encode_inner(&inputs.make_contiguous()[..max_len]).await;
            let group_len = self.scratch_inputs;
            match result {
                Ok(true) => {
                    self.encoded_inputs.extend(inputs.drain(..group_len));
                    break;
                }
                Ok(false) if encoded > 0 || group_len == 1 => break,
                Ok(false) => max_len = group_len / 2,
                // These errors come before the group reaches the compressor, so the payload is still consistent.
                Err(e)
                    if group_len > 1
                        && (e.is_recoverable() || matches!(e, RequestBuilderError::FailedToEncode { .. })) =>
                {
                    max_len = group_len / 2
                }
                Err(e) => {
                    inputs.pop_front();
                    return Err(e);
                }
            }
        }

        Ok(&self.encoded_inputs[encoded..])
    }

    /// Internal implementation of `encode` and `encode_group`.
    ///
    /// This method excludes any specific edge case/error handling (such as if the input is valid, or asserting we
    /// haven't hit input limits). `scratch_inputs` gives the number of inputs in the group, whatever the result.
    async fn encode_inner(&mut self, inputs: &[E::Input]) -> Result<bool, RequestBuilderError<E>> {
        self.encode_to_scratch_buffer(inputs)?;

        // If the group can't fit into the current request payload based on the uncompressed size limit, or isn't likely
        // to fit into the current request payload based on the estimated compressed size limit, then let the caller know:
        // this indicates that a flush must happen before trying to encode the same inputs again.
        let encoded_len = self.scratch_buf.len();
        let framing = self.next_input_framing();
        if self.would_exceed_limits(framing, encoded_len) {
            trace!(
                encoder = E::encoder_name(),
                endpoint = ?self.encoder.endpoint_uri(),
                encoded_len,
                uncompressed_len = self.uncompressed_len(),
                estimated_compressed_len = self.compression_estimator.estimated_len(),
                "Input would exceed endpoint size limits."
            );
            return Ok(false);
        }

        self.write_scratch_buffer(framing).await?;
        Ok(true)
    }

    /// Encodes a group of the leading `inputs` again into the current request payload, while the payload of an oversized
    /// request is split.
    ///
    /// Unlike `encode_inner`, this method doesn't use the compression estimator: the caller checks the compressed length
    /// once it finishes the payload.
    ///
    /// # Errors
    ///
    /// Returns `InputExceedsUncompressedLimit` if the group, with its framing, would take the payload over the
    /// uncompressed size limit. If the payload is empty, the error gives the length of a payload with only this group.
    async fn replay_group(&mut self, inputs: &[E::Input]) -> Result<(), RequestBuilderError<E>> {
        self.encode_to_scratch_buffer(inputs)?;

        let framing = self.next_input_framing();
        let uncompressed_len = self.uncompressed_len_with(framing, self.scratch_buf.len());
        if uncompressed_len > self.uncompressed_len_limit {
            return Err(RequestBuilderError::InputExceedsUncompressedLimit {
                encoded_len: uncompressed_len,
                uncompressed_len_limit: self.uncompressed_len_limit,
            });
        }

        self.write_scratch_buffer(framing).await
    }

    /// Encodes a group of the leading `inputs` into the scratch buffer, and sets `scratch_inputs` to its length.
    ///
    /// Nothing is written to the compressor, so that an input that is rejected or fails to encode leaves the current
    /// request payload exactly as it was. That includes any configured prefix/input separator, which would otherwise be
    /// left dangling.
    fn encode_to_scratch_buffer(&mut self, inputs: &[E::Input]) -> Result<(), RequestBuilderError<E>> {
        self.scratch_buf.clear();
        // If the encoder fails, any of the inputs can be the cause.
        self.scratch_inputs = inputs.len();
        self.scratch_inputs = self
            .encoder
            .encode_group(inputs, &mut self.scratch_buf)
            .context(FailedToEncode)?;

        // If the group would exceed the uncompressed size limit by itself, let the caller know.
        if self.scratch_buf.len() > self.uncompressed_len_limit {
            return Err(RequestBuilderError::InputExceedsUncompressedLimit {
                encoded_len: self.scratch_buf.len(),
                uncompressed_len_limit: self.uncompressed_len_limit,
            });
        }

        Ok(())
    }

    /// Writes `framing`, if any, and then the encoded input in the scratch buffer, to the compressor.
    async fn write_scratch_buffer(&mut self, framing: Option<InputFraming>) -> Result<(), RequestBuilderError<E>> {
        if let Some(framing) = framing {
            self.write_framing(framing.bytes(), framing.counts_towards_uncompressed_len())
                .await
                .context(Io)?;
        }
        self.flush_scratch_buffer().await.context(Io)?;

        trace!(
            encoder = E::encoder_name(),
            endpoint = ?self.encoder.endpoint_uri(),
            encoded_len = self.scratch_buf.len(),
            uncompressed_len = self.uncompressed_len(),
            estimated_compressed_len = self.compression_estimator.estimated_len(),
            "Wrote encoded input to compressor."
        );

        Ok(())
    }

    /// Flushes the current request payload.
    ///
    /// This resets the internal state and prepares the request builder for further encoding. If there is no data to
    /// flush, this method returns an empty vector.
    ///
    /// If the request payload exceeds a size limit, the inputs are split into as many requests as needed. Each request
    /// holds a contiguous range of the inputs, in the order they were encoded. An input that exceeds a size limit by
    /// itself is dropped, and gets a size error in place of its request: each result that is a recoverable error stands
    /// for exactly one input.
    ///
    /// # Errors
    ///
    /// If an error occurs while finalizing the compressor or creating the request, an error is returned in place of the
    /// request. Such an error isn't recoverable, and it can stand for more than one input.
    pub async fn flush(&mut self) -> Vec<FlushResult<E>> {
        if self.encoded_inputs.is_empty() {
            return vec![];
        }

        // Take the encoded inputs, so that the builder is empty when this returns, whatever happens. We give the vector
        // back afterwards to keep its allocation, as it's been sized up over time.
        let mut encoded_inputs = std::mem::take(&mut self.encoded_inputs);
        self.encoded_data_points = 0;

        let requests = self.flush_inputs(&encoded_inputs).await;

        encoded_inputs.clear();
        self.encoded_inputs = encoded_inputs;

        requests
    }

    /// Builds the requests for `inputs`, whose payload the compressor holds.
    async fn flush_inputs(&mut self, inputs: &[E::Input]) -> Vec<FlushResult<E>> {
        // Each range on the stack is a range of inputs to try in a request of its own. A range that's too large is split
        // in half, until each half fits or holds a single input. The stack holds at most one waiting range for each
        // level of splitting, and there are at most `log2(inputs.len())` levels, rounded up.
        //
        // The right half goes on the stack first, so that requests come out in the order the inputs were encoded.
        let mut requests = Vec::new();
        let mut ranges = Vec::new();
        ranges.push(0..inputs.len());

        // The compressor already holds the payload for the full range, so only the ranges after it need replaying.
        let mut replay = false;
        while let Some(range) = ranges.pop() {
            let range_inputs = &inputs[range.clone()];
            let replayed = if replay {
                self.replay_inputs(range_inputs).await
            } else {
                Ok(())
            };
            replay = true;

            let result = match replayed {
                Ok(()) => self.finish_request(range_inputs).await,
                Err(e) => Err(e),
            };
            match result {
                Err(e) if e.is_recoverable() && range.len() > 1 => {
                    trace!(
                        encoder = E::encoder_name(),
                        endpoint = ?self.encoder.endpoint_uri(),
                        encoded_inputs = range.len(),
                        "Splitting oversized request."
                    );

                    let pivot = range.start + range.len() / 2;
                    ranges.push(pivot..range.end);
                    ranges.push(range.start..pivot);
                }
                result => requests.push(self.log_if_unrecoverable(range_inputs, result)),
            }
        }

        requests
    }

    /// Encodes `inputs` again into the current request payload, which must be empty.
    ///
    /// On error, the payload is discarded, so that none of it can end up in the next request payload.
    async fn replay_inputs(&mut self, inputs: &[E::Input]) -> Result<(), RequestBuilderError<E>> {
        let mut remaining = inputs;
        while !remaining.is_empty() {
            if let Err(e) = self.replay_group(remaining).await {
                let _ = self.take_payload_compressor();
                return Err(e);
            }
            remaining = &remaining[self.scratch_inputs..];
        }

        Ok(())
    }

    /// Finishes the current request payload, and creates the request for `inputs`, the inputs that the payload holds.
    ///
    /// The builder starts a new, empty payload, whether or not this succeeds.
    ///
    /// # Errors
    ///
    /// Returns a size error if the finished payload exceeds a size limit, or an error if the payload can't be finished
    /// or the request can't be created.
    async fn finish_request(&mut self, inputs: &[E::Input]) -> FlushResult<E> {
        let (uncompressed_len, compressed_buf) = self.finish_payload().await?;

        let compressed_len = compressed_buf.len();
        if uncompressed_len > self.uncompressed_len_limit {
            return Err(RequestBuilderError::InputExceedsUncompressedLimit {
                encoded_len: uncompressed_len,
                uncompressed_len_limit: self.uncompressed_len_limit,
            });
        }
        if compressed_len > self.compressed_len_limit {
            return Err(RequestBuilderError::PayloadTooLarge {
                compressed_size_bytes: compressed_len,
                compressed_limit_bytes: self.compressed_len_limit,
            });
        }

        let inputs_written = inputs.len();
        let data_points_written = self.encoded_data_point_count(inputs);
        let request = self.create_request(compressed_buf, inputs)?;
        debug!(encoder = E::encoder_name(), endpoint = ?self.encoder.endpoint_uri(), uncompressed_len, compressed_len, inputs_written, data_points_written, "Flushing request.");

        Ok(FlushedRequest {
            inputs: inputs_written,
            data_points: data_points_written,
            uncompressed_len,
            request,
        })
    }

    /// Logs `result` if it is an unrecoverable error for the request for `inputs`, and returns `result` unchanged.
    fn log_if_unrecoverable(&self, inputs: &[E::Input], result: FlushResult<E>) -> FlushResult<E> {
        if let Err(e) = &result {
            if !e.is_recoverable() {
                // TODO: Propagate the number of inputs dropped in the returned error itself rather than logging here.
                error!(
                    encoder = E::encoder_name(),
                    endpoint = ?self.encoder.endpoint_uri(),
                    inputs_dropped = inputs.len(),
                    error = %e,
                    "Failed to build request. Inputs have been dropped."
                );
            }
        }
        result
    }

    /// Writes the payload suffix, if any, finalizes the compressor, and returns the uncompressed length of the payload
    /// and the compressed payload.
    ///
    /// The builder starts a new, empty payload, whether or not this succeeds.
    async fn finish_payload(&mut self) -> Result<(usize, FrozenChunkedBytesBuffer), RequestBuilderError<E>> {
        let suffix_result = match self.encoder.get_payload_suffix() {
            Some(suffix) => self.write_framing(suffix, false).await,
            None => Ok(()),
        };

        let uncompressed_len = self.uncompressed_len();
        let mut compressor = self.take_payload_compressor();
        suffix_result.context(Io)?;
        compressor.flush().await.context(Io)?;
        compressor.shutdown().await.context(Io)?;

        Ok((uncompressed_len, compressor.into_inner().freeze()))
    }

    fn encoded_data_point_count(&self, inputs: &[E::Input]) -> usize {
        inputs
            .iter()
            .map(|input| self.encoder.input_data_point_count(input))
            .sum()
    }

    fn create_request(
        &self, buffer: FrozenChunkedBytesBuffer, inputs: &[E::Input],
    ) -> Result<Request<FrozenChunkedBytesBuffer>, RequestBuilderError<E>> {
        let mut builder = Request::builder()
            .method(self.encoder.endpoint_method())
            .uri(self.encoder.endpoint_uri())
            .header(http::header::CONTENT_TYPE, self.encoder.content_type());

        if let Some(content_encoding) = self.compressor.content_encoding() {
            builder = builder.header(http::header::CONTENT_ENCODING, content_encoding);
        }

        for (name, value) in self.encoder.additional_headers() {
            builder = builder.header(name, value);
        }

        let mut request = builder.body(buffer).context(Http)?;
        self.encoder.add_input_headers(inputs, request.headers_mut());
        Ok(request)
    }
}

fn create_compressor(
    compression_scheme: CompressionScheme, buffer_chunk_size: usize,
) -> Compressor<ChunkedBytesBuffer> {
    Compressor::from_scheme(compression_scheme, ChunkedBytesBuffer::new(buffer_chunk_size))
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use http::{uri::PathAndQuery, HeaderMap, HeaderValue, Method, Uri};
    use http_body_util::BodyExt as _;
    use proptest::{collection::vec_deque as arb_vecdeque, prelude::*, string::string_regex};
    use saluki_io::compression::CompressionScheme;

    use super::{EndpointEncoder, FlushedRequest, RequestBuilder, RequestBuilderError};
    use crate::common::datadog::io::RB_BUFFER_CHUNK_SIZE;

    /// An input that `TestEncoder` fails to encode.
    const FAILING_INPUT: &str = "!fail";

    /// The header in which `TestEncoder` lists the inputs of a request.
    const INPUTS_HEADER: &str = "x-test-inputs";

    async fn create_request_builder(
        encoder: TestEncoder, compression_scheme: CompressionScheme,
    ) -> RequestBuilder<TestEncoder> {
        RequestBuilder::new(encoder, compression_scheme, RB_BUFFER_CHUNK_SIZE)
            .await
            .expect("should not fail to create request builder")
    }

    async fn create_no_compression_request_builder(encoder: TestEncoder) -> RequestBuilder<TestEncoder> {
        create_request_builder(encoder, CompressionScheme::noop()).await
    }

    async fn create_zstd_compression_request_builder(encoder: TestEncoder) -> RequestBuilder<TestEncoder> {
        create_request_builder(encoder, CompressionScheme::zstd_default()).await
    }

    async fn flush_and_validate_requests(
        mut request_builder: RequestBuilder<TestEncoder>, expected_request_bodies: Vec<String>,
    ) {
        let requests = request_builder.flush().await;
        assert_eq!(
            requests.len(),
            expected_request_bodies.len(),
            "got {} requests after flush, but expected {}",
            requests.len(),
            expected_request_bodies.len()
        );

        for (request, expected_request_body) in requests.into_iter().zip(expected_request_bodies) {
            let (request, expected_request_body) = match request {
                Ok(flushed) => (flushed.request, expected_request_body),
                Err(e) => panic!("failed to create request: {}", e),
            };

            // We want to make sure the request uses the intended URI and HTTP method, and that it has the expected Content-Type.
            let expected_uri = request_builder.encoder().endpoint_uri();
            let actual_uri = request.uri();
            assert_eq!(
                &expected_uri, actual_uri,
                "flushed request had unexpected URI: expected {}, got {}",
                expected_uri, actual_uri
            );

            let expected_method = request_builder.encoder().endpoint_method();
            let actual_method = request.method();
            assert_eq!(
                expected_method, *actual_method,
                "flushed request had unexpected method: expected {}, got {}",
                expected_method, actual_method
            );

            let expected_content_type = request_builder.encoder().content_type();
            let actual_content_type = request.headers().get(http::header::CONTENT_TYPE).unwrap();
            assert_eq!(
                expected_content_type, *actual_content_type,
                "flushed request had unexpected Content-Type: expected {:?}, got {:?}",
                expected_content_type, actual_content_type
            );

            // Now collect the request body and make sure it matches.
            let actual_request_body = request.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                expected_request_body.as_bytes(),
                actual_request_body,
                "flushed request body did not match expected body: expected {:?}, got {:?}",
                expected_request_body,
                actual_request_body
            );
        }
    }

    #[derive(Clone, Debug)]
    struct TestEncoder {
        compressed_size_limit: usize,
        uncompressed_size_limit: usize,
        endpoint_uri: &'static str,
        prefix: Option<&'static [u8]>,
        suffix: Option<&'static [u8]>,
        separator: Option<&'static [u8]>,
        /// The input that fails to encode. A test can change it after it encodes the input, to fail a replay.
        failing_input: &'static str,
        /// The largest number of inputs in a group. The encoder writes `+` between the inputs of a group.
        max_group_len: usize,
    }

    impl TestEncoder {
        fn new(compressed_size_limit: usize, uncompressed_size_limit: usize, endpoint_uri: &'static str) -> Self {
            Self {
                compressed_size_limit,
                uncompressed_size_limit,
                endpoint_uri,
                prefix: None,
                suffix: None,
                separator: None,
                failing_input: FAILING_INPUT,
                max_group_len: 1,
            }
        }

        fn with_max_group_len(mut self, max_group_len: usize) -> Self {
            self.max_group_len = max_group_len;
            self
        }

        fn with_delimiters(mut self, prefix: &'static [u8], suffix: &'static [u8], separator: &'static [u8]) -> Self {
            self.prefix = Some(prefix);
            self.suffix = Some(suffix);
            self.separator = Some(separator);
            self
        }
    }

    impl EndpointEncoder for TestEncoder {
        type Input = String;
        type EncodeError = std::io::Error;

        fn encoder_name() -> &'static str {
            "test_encoder"
        }

        fn compressed_size_limit(&self) -> usize {
            self.compressed_size_limit
        }

        fn uncompressed_size_limit(&self) -> usize {
            self.uncompressed_size_limit
        }

        fn input_data_point_count(&self, input: &Self::Input) -> usize {
            input.len()
        }

        fn encode(&mut self, input: &String, buffer: &mut Vec<u8>) -> Result<(), Self::EncodeError> {
            if input == self.failing_input {
                return Err(std::io::Error::other("failing input"));
            }

            // We just write the input string to the buffer as-is.
            buffer.extend_from_slice(input.as_bytes());
            Ok(())
        }

        fn encode_group(&mut self, inputs: &[String], buffer: &mut Vec<u8>) -> Result<usize, Self::EncodeError> {
            let group = &inputs[..inputs.len().min(self.max_group_len)];
            for (i, input) in group.iter().enumerate() {
                if i > 0 {
                    buffer.push(b'+');
                }
                self.encode(input, buffer)?;
            }
            Ok(group.len())
        }

        fn get_payload_prefix(&self) -> Option<&'static [u8]> {
            self.prefix
        }

        fn get_payload_suffix(&self) -> Option<&'static [u8]> {
            self.suffix
        }

        fn get_input_separator(&self) -> Option<&'static [u8]> {
            self.separator
        }

        fn endpoint_uri(&self) -> Uri {
            PathAndQuery::from_static(self.endpoint_uri).into()
        }

        fn endpoint_method(&self) -> Method {
            Method::POST
        }

        fn content_type(&self) -> HeaderValue {
            HeaderValue::from_static("application/text")
        }

        fn add_input_headers(&self, inputs: &[Self::Input], headers: &mut HeaderMap) {
            let value = HeaderValue::from_str(&inputs.join("|")).expect("test inputs should be valid header values");
            headers.insert(INPUTS_HEADER, value);
        }
    }

    /// The parts of a flushed request that the split tests compare.
    #[derive(Debug, PartialEq)]
    struct CollectedRequest {
        inputs: usize,
        data_points: usize,
        uncompressed_len: usize,
        body: String,
        inputs_header: String,
    }

    impl CollectedRequest {
        /// Returns the request that `TestEncoder`, with `[`, `]`, and `,` as delimiters and no compression, makes for
        /// `inputs`.
        fn delimited(inputs: &[&str]) -> Self {
            let body = format!("[{}]", inputs.join(","));
            Self {
                inputs: inputs.len(),
                data_points: inputs.iter().map(|input| input.len()).sum(),
                uncompressed_len: body.len(),
                body,
                inputs_header: inputs.join("|"),
            }
        }

        /// Returns the request that `TestEncoder`, with no delimiters and no compression, makes for `inputs`.
        fn not_delimited(inputs: &[&str]) -> Self {
            let body = inputs.concat();
            Self {
                inputs: inputs.len(),
                data_points: body.len(),
                uncompressed_len: body.len(),
                body,
                inputs_header: inputs.join("|"),
            }
        }
    }

    /// Flushes the request builder, and returns each request, or the error that took its place, in order.
    async fn flush_requests(
        request_builder: &mut RequestBuilder<TestEncoder>,
    ) -> Vec<Result<CollectedRequest, RequestBuilderError<TestEncoder>>> {
        let mut flushed = Vec::new();
        for result in request_builder.flush().await {
            let flushed_request = match result {
                Ok(FlushedRequest {
                    inputs,
                    data_points,
                    uncompressed_len,
                    request,
                }) => {
                    let inputs_header = request.headers()[INPUTS_HEADER].to_str().unwrap().to_string();
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    Ok(CollectedRequest {
                        inputs,
                        data_points,
                        uncompressed_len,
                        body: String::from_utf8(body.to_vec()).unwrap(),
                        inputs_header,
                    })
                }
                Err(e) => Err(e),
            };
            flushed.push(flushed_request);
        }
        flushed
    }

    #[test]
    fn request_builder_error_only_size_errors_are_recoverable() {
        // Documented recoverability rule: an input that's too large for a request is recoverable, because the builder
        // drops that input and stays usable. Every other variant is unrecoverable (static failure or unrecoverable
        // inconsistent state).
        let recoverable: Vec<RequestBuilderError<TestEncoder>> = vec![
            RequestBuilderError::PayloadTooLarge {
                compressed_size_bytes: 100,
                compressed_limit_bytes: 10,
            },
            RequestBuilderError::InputExceedsUncompressedLimit {
                encoded_len: 10,
                uncompressed_len_limit: 5,
            },
        ];
        for error in &recoverable {
            assert!(error.is_recoverable(), "{error:?} should be recoverable");
        }

        let http_error = http::Request::builder()
            .header("invalid\nheader", "value")
            .body(())
            .expect_err("invalid header should fail to build the request");
        let unrecoverable: Vec<RequestBuilderError<TestEncoder>> = vec![
            RequestBuilderError::UncompressedSizeLimitTooLow {
                uncompressed_size_limit: 1,
                prefix_len: 1,
                suffix_len: 1,
            },
            RequestBuilderError::InputExceedsDataPointLimit {
                data_point_count: 10,
                data_point_limit: 5,
            },
            RequestBuilderError::InvalidInput {
                input: "bad-input".to_string(),
            },
            RequestBuilderError::FailedToEncode {
                source: std::io::Error::other("invalid input"),
            },
            RequestBuilderError::Io {
                source: std::io::Error::other("disk full"),
            },
            RequestBuilderError::Http { source: http_error },
        ];

        for error in &unrecoverable {
            assert!(!error.is_recoverable(), "{error:?} should not be recoverable");
        }
    }

    #[tokio::test]
    async fn basic_not_delimited() {
        // Create a basic request builder with no (un)compressed size limits, and no prefix/suffix.
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit");
        let mut request_builder = create_no_compression_request_builder(encoder.clone()).await;

        // Without any prefix/suffix, and no compression, the request body should simply be concatenation of the inputs.
        let inputs = vec!["hello, world!".to_string(), "foo".to_string(), "bar".to_string()];
        let expected_body = inputs.join("");

        // Encode the inputs, flush the request(s), and validate them.
        for input in inputs {
            request_builder.encode(input).await.unwrap();
        }

        flush_and_validate_requests(request_builder, vec![expected_body]).await;
    }

    #[tokio::test]
    async fn basic_delimited_single() {
        // Create a basic request builder with no (un)compressed size limits. Our encoder will write a prefix and suffix
        // that simulates writing a JSON payload, where the body is a JSON array with individual inputs as array items.
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit").with_delimiters(b"[", b"]", b",");
        let mut request_builder = create_no_compression_request_builder(encoder.clone()).await;

        // We have to do a little extra work here to construct the expected body, since we have a prefix and suffix and
        // separator and all of that.
        let inputs = vec!["\"hello, world!\"".to_string()];
        let expected_body = format!("[{}]", inputs[0]);

        // Encode the inputs, flush the request(s), and validate them.
        for input in inputs {
            request_builder.encode(input).await.unwrap();
        }

        flush_and_validate_requests(request_builder, vec![expected_body]).await;
    }

    #[tokio::test]
    async fn basic_delimited_multiple() {
        // Create a basic request builder with no (un)compressed size limits. Our encoder will write a prefix and suffix
        // that simulates writing a JSON payload, where the body is a JSON array with individual inputs as array items.
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit").with_delimiters(b"[", b"]", b",");
        let mut request_builder = create_no_compression_request_builder(encoder.clone()).await;

        // We have to do a little extra work here to construct the expected body, since we have a prefix and suffix and
        // separator and all of that.
        let inputs = vec![
            "\"hello, world!\"".to_string(),
            "\"foo\"".to_string(),
            "\"bar\"".to_string(),
        ];
        let expected_body = format!("[{}]", inputs.join(","));

        // Encode the inputs, flush the request(s), and validate them.
        for input in inputs {
            request_builder.encode(input).await.unwrap();
        }

        flush_and_validate_requests(request_builder, vec![expected_body]).await;
    }

    #[tokio::test]
    async fn split_oversized_request_not_delimited() {
        // Generate some inputs that will exceed the compressed size limit when combined.
        let inputs = vec![
            "mary had a little lamb and its fleece was white as snow".to_string(),
            "and everywhere that mary went the lamb was sure to go".to_string(),
            "it followed her to school one day which was against the rule".to_string(),
            "it made the children laugh and play to see a lamb at school".to_string(),
        ];

        // Create a basic request builder with no (un)compressed size limits, and no prefix/suffix.
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit");
        let mut request_builder = create_no_compression_request_builder(encoder).await;

        // Encode the inputs, which should all fit into the request payload.
        for input in &inputs {
            request_builder.encode(input.clone()).await.unwrap();
        }

        // Now we attempt to flush, but first, we'll adjust our limits to force the builder to split the request,
        // specifically the compressed size limit.
        //
        // All we care about is triggering the logic, so just set the compressed size limit to the sum of all inputs,
        // minus one, to ensure it's smaller than the actual compressed size.
        request_builder.set_custom_len_limits(usize::MAX, inputs.iter().map(|s| s.len()).sum::<usize>() - 1);

        let expected_request_bodies = vec![
            format!("{}{}", inputs[0], inputs[1]),
            format!("{}{}", inputs[2], inputs[3]),
        ];
        flush_and_validate_requests(request_builder, expected_request_bodies).await;
    }

    #[tokio::test]
    async fn split_oversized_request_tracks_data_points_written() {
        let inputs = vec!["aaaa".to_string(), "bb".to_string(), "ccc".to_string(), "d".to_string()];

        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit");
        let mut request_builder = create_no_compression_request_builder(encoder).await;

        for input in &inputs {
            request_builder.encode(input.clone()).await.unwrap();
        }

        request_builder.set_custom_len_limits(usize::MAX, inputs.iter().map(|s| s.len()).sum::<usize>() - 1);

        let requests = request_builder.flush().await;
        assert_eq!(requests.len(), 2);

        let mut actual = Vec::new();
        for request in requests {
            let FlushedRequest {
                inputs: events,
                data_points,
                uncompressed_len,
                request,
            } = request.expect("split request should be created");
            let body = request.into_body().collect().await.unwrap().to_bytes();
            // No compression is configured, so the uncompressed size is the size of the body.
            assert_eq!(uncompressed_len, body.len());
            actual.push((events, data_points, String::from_utf8(body.to_vec()).unwrap()));
        }

        assert_eq!(
            actual,
            vec![
                (
                    2,
                    inputs[0].len() + inputs[1].len(),
                    format!("{}{}", inputs[0], inputs[1])
                ),
                (
                    2,
                    inputs[2].len() + inputs[3].len(),
                    format!("{}{}", inputs[2], inputs[3])
                ),
            ]
        );
    }

    #[tokio::test]
    async fn split_oversized_request_delimited() {
        // Generate some inputs that will exceed the compressed size limit when combined.
        let inputs = vec![
            "mary had a little lamb and its fleece was white as snow".to_string(),
            "and everywhere that mary went the lamb was sure to go".to_string(),
            "it followed her to school one day which was against the rule".to_string(),
            "it made the children laugh and play to see a lamb at school".to_string(),
        ];

        // Create a basic request builder with no (un)compressed size limits, and no prefix/suffix.
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit").with_delimiters(b"[", b"]", b",");
        let mut request_builder = create_no_compression_request_builder(encoder).await;

        // Encode the inputs, which should all fit into the request payload.
        for input in &inputs {
            request_builder.encode(input.clone()).await.unwrap();
        }

        // Now we attempt to flush, but first, we'll adjust our limits to force the builder to split the request,
        // specifically the compressed size limit.
        //
        // All we care about is triggering the logic, so just set the compressed size limit to the sum of all inputs,
        // which is shorter than what it will generate when including the prefix, suffix, and input separators.
        request_builder.set_custom_len_limits(usize::MAX, inputs.iter().map(|s| s.len()).sum());

        let expected_request_bodies = vec![
            format!("[{},{}]", inputs[0], inputs[1]),
            format!("[{},{}]", inputs[2], inputs[3]),
        ];
        flush_and_validate_requests(request_builder, expected_request_bodies).await;
    }

    #[tokio::test]
    async fn obeys_max_inputs_per_payload() {
        // Generate some simple inputs.
        let input1 = "input1".to_string();
        let input2 = "input2".to_string();
        let input3 = "input3".to_string();

        // Create a regular ol' request builder with unlimited (un)compressed size limits, and no limit on the number of
        // inputs per payload.
        //
        // We should be able to encode three inputs without issue.
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit");
        let mut request_builder = create_no_compression_request_builder(encoder.clone()).await;

        assert_eq!(None, request_builder.encode(input1.clone()).await.unwrap());
        assert_eq!(None, request_builder.encode(input2.clone()).await.unwrap());
        assert_eq!(None, request_builder.encode(input3.clone()).await.unwrap());

        // Now create a request builder with unlimited (un)compressed size limits, but a limit of 2 inputs per payload.
        //
        // We should only be able to encode two of the inputs before we're signaled to flush.
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        request_builder.with_max_inputs_per_payload(2);

        assert_eq!(None, request_builder.encode(input1).await.unwrap());
        assert_eq!(None, request_builder.encode(input2).await.unwrap());
        assert_eq!(Some(input3.clone()), request_builder.encode(input3).await.unwrap());

        // Since we know we could fit the same three inputs in the first request builder when there was no limit on the
        // number of inputs per payload, we know we're not being instructed to flush here due to hitting (un)compressed
        // size limits.
    }

    #[tokio::test]
    async fn obeys_max_data_points_per_payload() {
        // TestEncoder uses input.len() as the data point count, so each character is one data point.
        // "aaa" = 3 points, "bbb" = 3 points, "ccc" = 3 points.
        let input1 = "aaa".to_string();
        let input2 = "bbb".to_string();
        let input3 = "ccc".to_string();

        // No data point limit — all three fit.
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit");
        let mut request_builder = create_no_compression_request_builder(encoder.clone()).await;

        assert_eq!(None, request_builder.encode(input1.clone()).await.unwrap());
        assert_eq!(None, request_builder.encode(input2.clone()).await.unwrap());
        assert_eq!(None, request_builder.encode(input3.clone()).await.unwrap());

        // Limit of 6 data points — first two inputs fit (3 + 3 = 6), third is returned to caller.
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        request_builder.with_max_data_points_per_payload(6);

        assert_eq!(None, request_builder.encode(input1).await.unwrap());
        assert_eq!(None, request_builder.encode(input2).await.unwrap());
        assert_eq!(Some(input3.clone()), request_builder.encode(input3).await.unwrap());
    }

    #[tokio::test]
    async fn input_exceeding_max_data_points_returns_error() {
        // An input whose data point count exceeds the limit alone must return an error (not Ok(Some)),
        // so the caller is not signaled to flush an empty buffer (which would panic).
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit");
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        request_builder.with_max_data_points_per_payload(2);

        // "hello" has 5 data points > limit of 2.
        let result = request_builder.encode("hello".to_string()).await;
        match result {
            Err(RequestBuilderError::InputExceedsDataPointLimit {
                data_point_count,
                data_point_limit,
            }) => {
                assert_eq!(data_point_count, 5);
                assert_eq!(data_point_limit, 2);
            }
            other => panic!("expected InputExceedsDataPointLimit, got: {:?}", other),
        }
    }

    #[tokio::test]
    async fn uncompressed_size_limit_too_small() {
        // Make sure that we can't build a request builder with an uncompressed size limit that is smaller than the
        // minimum payload size: we calculate the minimum payload size as the sum of the configured prefix and suffix,
        // plus one.
        //
        // This is, conceptually, the smallest possible payload that could be written that isn't empty.
        let prefix = b"[";
        let suffix = b"]";

        let encoder =
            TestEncoder::new(usize::MAX, prefix.len() + suffix.len(), "/submit").with_delimiters(prefix, suffix, b"");

        let maybe_request_builder =
            RequestBuilder::new(encoder, CompressionScheme::zstd_default(), RB_BUFFER_CHUNK_SIZE).await;
        match maybe_request_builder {
            Ok(_) => panic!("building request builder should not succeed"),
            Err(e) => match e {
                RequestBuilderError::UncompressedSizeLimitTooLow {
                    uncompressed_size_limit,
                    prefix_len,
                    suffix_len,
                } => {
                    assert_eq!(uncompressed_size_limit, prefix.len() + suffix.len());
                    assert_eq!(prefix_len, prefix.len());
                    assert_eq!(suffix_len, suffix.len());
                }
                _ => panic!("expected UncompressedSizeLimitTooLow error, got: {:?}", e),
            },
        }
    }

    // Property test min/max size constants used for both generating inputs but also calculating derived sizes.
    //
    // These constants are set in a way where we generate big enough inputs to actually cause the compressor to flush output
    // data to the underlying writer before request payloads are flushed, so that we properly exercise the compression
    // estimator.
    const PROP_TEST_ARB_PAYLOAD_MIN_LEN: usize = 512;
    const PROP_TEST_ARB_PAYLOAD_MAX_LEN: usize = 2048;
    const PROP_TEST_ARB_PAYLOAD_AVG_LEN: usize =
        PROP_TEST_ARB_PAYLOAD_MIN_LEN + ((PROP_TEST_ARB_PAYLOAD_MAX_LEN - PROP_TEST_ARB_PAYLOAD_MIN_LEN) / 2);

    const PROP_TEST_MIN_PAYLOADS: usize = 64;
    const PROP_TEST_MAX_PAYLOADS: usize = 192;
    const PROP_TEST_AVG_PAYLOADS: usize =
        PROP_TEST_MIN_PAYLOADS + ((PROP_TEST_MAX_PAYLOADS - PROP_TEST_MIN_PAYLOADS) / 2);

    fn arb_payloads() -> impl Strategy<Value = VecDeque<String>> {
        // Very crude approximation of a random binary/hexadecimal-y payload.
        let payload_regex = format!(
            "[a-zA-Z0-9]{{{},{}}}",
            PROP_TEST_ARB_PAYLOAD_MIN_LEN, PROP_TEST_ARB_PAYLOAD_MAX_LEN
        );
        let payload_strategy = string_regex(&payload_regex).expect("should not fail to create arb_payload regex");

        arb_vecdeque(payload_strategy, PROP_TEST_MIN_PAYLOADS..=PROP_TEST_MAX_PAYLOADS)
    }

    #[test_strategy::proptest(async = "tokio")]
    #[cfg_attr(miri, ignore)]
    async fn property_test_encode_and_flush(#[strategy(arb_payloads())] mut inputs: VecDeque<String>) {
        let original_inputs_len = inputs.len();

        // Create our request builder with lowered limits just so the test can actually exercise them.
        //
        // We calculate these limits based on the input sizing to try and ensure that we have a strong chance of
        // having to actually split the payload into subpayloads due to exceeding the compressed length limit. We do
        // this by setting the compressed limit to 40% of the average payload length multiplied by the number of inputs.
        //
        // Given the randomness of the inputs, and thus their lack of compressibility, this should yield many splits.
        let uncompressed_limit = (PROP_TEST_ARB_PAYLOAD_MAX_LEN * original_inputs_len) * 2;
        let compressed_limit = ((PROP_TEST_ARB_PAYLOAD_AVG_LEN * original_inputs_len) as f64 * 0.4) as usize;

        let encoder = TestEncoder::new(compressed_limit, uncompressed_limit, "/fake/endpoint");
        let mut request_builder = RequestBuilder::new(encoder, CompressionScheme::zstd_default(), 2048)
            .await
            .expect("should not fail to create request builder");

        // Set our "maximum inputs per payload" limit to the average number of inputs to also ensure we have a good
        // chance of exercising that logic as well.
        request_builder.with_max_inputs_per_payload(PROP_TEST_AVG_PAYLOADS);

        // Go through for each input, and encode it. We also capture a copy of the input for later verification.
        //
        // If we're given back the item during encoding and a flush is indicated, we do trigger a flush... but we
        // take the requests and just dump out their contents for later verification.
        let mut flushed_inputs_len = 0;

        while let Some(input) = inputs.pop_front() {
            let original_input = match request_builder.encode(input).await {
                Ok(None) => continue,
                Ok(Some(original_input)) => original_input,
                Err(_) => panic!("should not fail to encode input in general"),
            };

            // We were instructed to flush, so we do so.
            flushed_inputs_len += flush_and_count_inputs(&mut request_builder).await?;

            // Try again to encode our input after flushing.
            match request_builder.encode(original_input).await {
                Ok(None) => continue,
                Ok(Some(_)) => panic!("should not fail to encode an input after flushing"),
                Err(_) => panic!("should not fail to encode input in general"),
            };
        }

        // One final flush to capture anything still in the request builder.
        flushed_inputs_len += flush_and_count_inputs(&mut request_builder).await?;

        prop_assert_eq!(original_inputs_len, flushed_inputs_len);
    }

    #[test_strategy::proptest(async = "tokio")]
    #[cfg_attr(miri, ignore)]
    async fn property_test_encode_group_and_flush(
        #[strategy(arb_payloads())] inputs: VecDeque<String>, #[strategy(1..=32_usize)] max_group_len: usize,
        #[strategy(1..=PROP_TEST_AVG_PAYLOADS)] max_inputs_per_payload: usize,
        #[strategy(PROP_TEST_ARB_PAYLOAD_MIN_LEN..=PROP_TEST_ARB_PAYLOAD_AVG_LEN * 8)] uncompressed_limit: usize,
        #[strategy(PROP_TEST_ARB_PAYLOAD_MIN_LEN..=PROP_TEST_ARB_PAYLOAD_AVG_LEN * 8)] compressed_limit: usize,
    ) {
        // Without compression, an input fits in a request by itself if its length is within both limits. These inputs
        // are sent in order, whatever the groups, and the others are dropped one by one.
        let limit = uncompressed_limit.min(compressed_limit);
        let expected = inputs
            .iter()
            .filter(|input| input.len() <= limit)
            .cloned()
            .collect::<Vec<_>>();
        let expected_drops = inputs.len() - expected.len();

        let encoder =
            TestEncoder::new(compressed_limit, uncompressed_limit, "/submit").with_max_group_len(max_group_len);
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        request_builder.with_max_inputs_per_payload(max_inputs_per_payload);

        let mut sent = Vec::new();
        let mut drops = 0;
        let mut inputs = inputs;
        loop {
            let full = match request_builder.encode_group(&mut inputs).await {
                Ok(encoded) => encoded.is_empty(),
                Err(e) => {
                    prop_assert!(e.is_recoverable(), "unexpected error: {:?}", e);
                    drops += 1;
                    false
                }
            };
            if full {
                let requests = flush_requests(&mut request_builder).await;
                if requests.is_empty() {
                    // Only an empty builder with no inputs left has nothing to flush: the payload has no framing, so an
                    // input that doesn't fit in an empty payload gives an error.
                    prop_assert!(inputs.is_empty());
                    break;
                }
                for request in requests {
                    match request {
                        Ok(request) => {
                            prop_assert!(request.body.len() <= limit);
                            prop_assert!(request.inputs <= max_inputs_per_payload);
                            sent.extend(request.inputs_header.split('|').map(str::to_string));
                        }
                        Err(e) => {
                            prop_assert!(e.is_recoverable(), "unexpected error: {:?}", e);
                            drops += 1;
                        }
                    }
                }
            }
        }

        prop_assert_eq!(sent, expected);
        prop_assert_eq!(drops, expected_drops);
    }

    /// Flushes the request builder, and returns the number of inputs in its requests.
    ///
    /// Every input of the property tests fits in a request by itself, so every input must be in a request, however
    /// many times the builder splits the batch.
    async fn flush_and_count_inputs(request_builder: &mut RequestBuilder<TestEncoder>) -> Result<usize, TestCaseError> {
        let mut flushed_inputs_len = 0;
        for request in request_builder.flush().await {
            match request {
                Ok(flushed) => flushed_inputs_len += flushed.inputs,
                Err(e) => prop_assert!(false, "every input should fit in a request: {:?}", e),
            }
        }
        Ok(flushed_inputs_len)
    }

    #[tokio::test]
    async fn first_input_larger_than_compressed_limit_does_not_panic() {
        // Regression test for a panic triggered when the very first metric's uncompressed encoded
        // size exceeded the configured compressed size limit.
        //
        // Previously, `CompressionEstimator::would_write_exceed_threshold` had an early exit that
        // returned `true` when `len > threshold`, even before any compressed data had been written.
        // This caused `encode_inner` to return `Ok(false)` (signal to flush), but since nothing had
        // been written, `flush()` returned an empty vec, hitting:
        //   panic!("builder told us to flush, but gave us nothing")
        //
        // The fix removes that early exit. When no compressed data has been written yet, the
        // estimator returns `false` (allow the write), so the large input proceeds to the compressor
        // rather than triggering a premature flush of an empty builder.
        let large_input = "x".repeat(10_000);

        // Compressed limit set below the uncompressed input length to trigger the old bug.
        let encoder = TestEncoder::new(1_000, usize::MAX, "/submit");
        let mut request_builder = create_zstd_compression_request_builder(encoder).await;

        // This must not panic. The input may produce an oversized payload on flush, but that is
        // handled gracefully — the important invariant is that encode itself does not panic.
        let result = request_builder.encode(large_input).await;
        assert!(result.is_ok(), "encode returned an error: {:?}", result.err());
    }

    #[tokio::test]
    async fn input_over_uncompressed_limit_leaves_payload_unchanged() {
        // `[a,b]` is 5 bytes, so `c` and its separator would take the payload over the limit.
        let encoder = TestEncoder::new(usize::MAX, 6, "/submit").with_delimiters(b"[", b"]", b",");
        let mut request_builder = create_no_compression_request_builder(encoder).await;

        assert_eq!(None, request_builder.encode("a".to_string()).await.unwrap());
        assert_eq!(None, request_builder.encode("b".to_string()).await.unwrap());
        assert_eq!(
            Some("cc".to_string()),
            request_builder.encode("cc".to_string()).await.unwrap()
        );

        let requests = request_builder.flush().await;
        let FlushedRequest { request, .. } = requests.into_iter().next().unwrap().unwrap();
        assert_eq!(b"[a,b]", &request.into_body().collect().await.unwrap().to_bytes()[..]);

        assert_eq!(None, request_builder.encode("cc".to_string()).await.unwrap());
        flush_and_validate_requests(request_builder, vec!["[cc]".to_string()]).await;
    }

    #[tokio::test]
    async fn flushed_request_reports_uncompressed_size_with_framing() {
        // The reported size is that of the payload before compression, framing included, not the size of the body.
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit").with_delimiters(b"[", b"]", b",");
        let mut request_builder = create_zstd_compression_request_builder(encoder).await;

        assert_eq!(None, request_builder.encode("alpha".to_string()).await.unwrap());
        assert_eq!(None, request_builder.encode("beta".to_string()).await.unwrap());

        let mut requests = request_builder.flush().await;
        assert_eq!(requests.len(), 1);
        let flushed = requests.remove(0).expect("request should be created");
        assert_eq!(flushed.inputs, 2);
        assert_eq!(flushed.uncompressed_len, "[alpha,beta]".len());
    }

    #[tokio::test]
    async fn input_that_cannot_fit_with_framing_leaves_empty_payload_unchanged() {
        // `aaaaa` fits under the limit by itself, but not once the prefix and suffix are added, so even an empty payload
        // rejects it.
        let encoder = TestEncoder::new(usize::MAX, 5, "/submit").with_delimiters(b"[", b"]", b",");
        let mut request_builder = create_no_compression_request_builder(encoder).await;

        for _ in 0..2 {
            assert_eq!(
                Some("aaaaa".to_string()),
                request_builder.encode("aaaaa".to_string()).await.unwrap()
            );
            assert!(request_builder.flush().await.is_empty());
        }

        assert_eq!(None, request_builder.encode("b".to_string()).await.unwrap());
        flush_and_validate_requests(request_builder, vec!["[b]".to_string()]).await;
    }

    #[tokio::test]
    async fn input_that_fails_to_encode_leaves_payload_unchanged() {
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit").with_delimiters(b"[", b"]", b",");

        // A failure before the first input mustn't leave a payload prefix behind.
        let mut request_builder = create_no_compression_request_builder(encoder.clone()).await;
        let result = request_builder.encode(FAILING_INPUT.to_string()).await;
        assert!(matches!(result, Err(RequestBuilderError::FailedToEncode { .. })));
        request_builder.encode("a".to_string()).await.unwrap();
        flush_and_validate_requests(request_builder, vec!["[a]".to_string()]).await;

        // A failure after the first input mustn't leave an input separator behind.
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        request_builder.encode("a".to_string()).await.unwrap();
        let result = request_builder.encode(FAILING_INPUT.to_string()).await;
        assert!(matches!(result, Err(RequestBuilderError::FailedToEncode { .. })));
        request_builder.encode("b".to_string()).await.unwrap();
        flush_and_validate_requests(request_builder, vec!["[a,b]".to_string()]).await;
    }

    #[tokio::test]
    async fn split_keeps_every_input_that_fits_by_itself() {
        // Regression test for #3488: a split halved an oversized request once. When a half was still too large, all of
        // its inputs were dropped, even the ones that fit in a request by themselves.
        let large_input = "x".repeat(32);
        let inputs = ["a1", "a2", large_input.as_str(), "a3", "a4"];

        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit").with_delimiters(b"[", b"]", b",");
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        for input in inputs {
            assert_eq!(None, request_builder.encode(input.to_string()).await.unwrap());
        }

        // Pairs of small inputs fit under the compressed limit, and the large input doesn't fit by itself.
        let limit = "[a1,a2]".len();
        request_builder.set_custom_len_limits(usize::MAX, limit);
        let mut flushed = flush_requests(&mut request_builder).await;
        assert_eq!(flushed.len(), 3, "{flushed:?}");
        match flushed.remove(1) {
            Err(RequestBuilderError::PayloadTooLarge {
                compressed_size_bytes,
                compressed_limit_bytes,
            }) => {
                assert_eq!(compressed_size_bytes, large_input.len() + 2);
                assert_eq!(compressed_limit_bytes, limit);
            }
            other => panic!("expected PayloadTooLarge for the large input, got: {other:?}"),
        }
        let requests = flushed.into_iter().map(Result::unwrap).collect::<Vec<_>>();
        assert_eq!(
            requests,
            vec![
                CollectedRequest::delimited(&["a1", "a2"]),
                CollectedRequest::delimited(&["a3", "a4"]),
            ]
        );

        // The builder starts over empty.
        request_builder.set_custom_len_limits(usize::MAX, usize::MAX);
        request_builder.encode("next".to_string()).await.unwrap();
        flush_and_validate_requests(request_builder, vec!["[next]".to_string()]).await;
    }

    #[tokio::test]
    async fn split_makes_as_many_requests_as_the_inputs_need() {
        let inputs = ["aaaa", "bbbb", "cccc", "dddd", "eeee", "ffff"];

        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit");
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        for input in inputs {
            assert_eq!(None, request_builder.encode(input.to_string()).await.unwrap());
        }

        // Every input fits by itself, and at most two inputs fit in a request. Each half of three inputs is too large.
        request_builder.set_custom_len_limits(usize::MAX, 8);
        let requests = flush_requests(&mut request_builder)
            .await
            .into_iter()
            .map(|result| result.expect("every input fits in a request by itself"))
            .collect::<Vec<_>>();
        assert_eq!(
            requests,
            vec![
                CollectedRequest::not_delimited(&["aaaa"]),
                CollectedRequest::not_delimited(&["bbbb", "cccc"]),
                CollectedRequest::not_delimited(&["dddd"]),
                CollectedRequest::not_delimited(&["eeee", "ffff"]),
            ]
        );
    }

    #[tokio::test]
    async fn split_replays_inputs_under_the_uncompressed_limit() {
        // Under the 20-byte uncompressed limit, the second input doesn't fit with the first one. Then it fits by
        // itself, fits by itself only without the payload prefix and suffix, or doesn't fit at all.
        let fitting_second = "a longer second";
        let framed_second = "nineteen bytes long";
        let large_second = "a much longer second input";
        let cases = [
            (fitting_second, None),
            (framed_second, Some(framed_second.len() + 2)),
            (large_second, Some(large_second.len())),
        ];
        for (second_input, expected_error_len) in cases {
            let inputs = ["first", second_input, "third", "fourth"];

            let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit").with_delimiters(b"[", b"]", b",");
            let mut request_builder = create_no_compression_request_builder(encoder).await;
            for input in inputs {
                request_builder.encode(input.to_string()).await.unwrap();
            }

            request_builder.set_custom_len_limits(20, 20);
            let mut flushed = flush_requests(&mut request_builder).await;
            assert_eq!(flushed.len(), 3, "{second_input}: {flushed:?}");
            match (flushed.remove(1), expected_error_len) {
                (Ok(request), None) => assert_eq!(request, CollectedRequest::delimited(&[second_input])),
                (
                    Err(RequestBuilderError::InputExceedsUncompressedLimit {
                        encoded_len,
                        uncompressed_len_limit,
                    }),
                    Some(expected_len),
                ) => {
                    assert_eq!(encoded_len, expected_len, "{second_input}");
                    assert_eq!(uncompressed_len_limit, 20, "{second_input}");
                }
                (other, _) => panic!("{second_input}: unexpected result for the second input: {other:?}"),
            }
            let requests = flushed.into_iter().map(Result::unwrap).collect::<Vec<_>>();
            assert_eq!(
                requests,
                vec![
                    CollectedRequest::delimited(&["first"]),
                    CollectedRequest::delimited(&["third", "fourth"]),
                ],
                "{second_input}"
            );

            request_builder.encode("next".to_string()).await.unwrap();
            flush_and_validate_requests(request_builder, vec!["[next]".to_string()]).await;
        }
    }

    #[tokio::test]
    async fn split_request_that_fails_to_encode_is_discarded() {
        let inputs = ["a", "b", "c", "d"];

        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit").with_delimiters(b"[", b"]", b",");
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        for input in inputs {
            request_builder.encode(input.to_string()).await.unwrap();
        }

        // Force a split that each half fits under, and make the second input of the first half fail to encode again.
        // The first half is dropped as a whole, and none of it may leak into the second half, or into the next request.
        request_builder.set_custom_len_limits(usize::MAX, "[a,b]".len());
        request_builder.encoder_mut().failing_input = "b";
        let mut flushed = flush_requests(&mut request_builder).await;
        assert_eq!(flushed.len(), 2, "{flushed:?}");
        assert!(matches!(
            flushed.remove(0),
            Err(RequestBuilderError::FailedToEncode { .. })
        ));
        assert_eq!(
            flushed.remove(0).expect("second half should be created"),
            CollectedRequest::delimited(&["c", "d"])
        );

        request_builder.set_custom_len_limits(usize::MAX, usize::MAX);
        request_builder.encode("next".to_string()).await.unwrap();
        flush_and_validate_requests(request_builder, vec!["[next]".to_string()]).await;
    }

    /// Returns `inputs` as the queue that `RequestBuilder::encode_group` takes.
    fn queue(inputs: &[&str]) -> VecDeque<String> {
        inputs.iter().map(|input| input.to_string()).collect()
    }

    /// Flushes the request builder, and returns the body of each request.
    async fn flush_bodies(request_builder: &mut RequestBuilder<TestEncoder>) -> Vec<String> {
        flush_requests(request_builder)
            .await
            .into_iter()
            .map(|result| result.expect("every input fits in a request by itself").body)
            .collect()
    }

    #[tokio::test]
    async fn encode_group_takes_the_leading_inputs_that_the_encoder_groups() {
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit")
            .with_delimiters(b"[", b"]", b",")
            .with_max_group_len(2);
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        request_builder.with_max_inputs_per_payload(4);

        let mut inputs = queue(&["a", "b", "c", "d", "e"]);
        assert_eq!(request_builder.encode_group(&mut inputs).await.unwrap(), ["a", "b"]);
        // A group shares the payload with inputs that are encoded one at a time.
        assert_eq!(None, request_builder.encode("x".to_string()).await.unwrap());
        // The payload has room for one more input, so the group is shorter than the encoder allows.
        assert_eq!(request_builder.encode_group(&mut inputs).await.unwrap(), ["c"]);
        assert!(request_builder.encode_group(&mut inputs).await.unwrap().is_empty());
        assert_eq!(inputs, ["d", "e"]);
        assert_eq!(flush_bodies(&mut request_builder).await, ["[a+b,x,c]"]);

        assert_eq!(request_builder.encode_group(&mut inputs).await.unwrap(), ["d", "e"]);
        assert!(inputs.is_empty());
        assert!(request_builder.encode_group(&mut inputs).await.unwrap().is_empty());
        assert_eq!(flush_bodies(&mut request_builder).await, ["[d+e]"]);
    }

    #[tokio::test]
    async fn encode_group_tries_smaller_groups_only_in_an_empty_payload() {
        let encoder = TestEncoder::new(usize::MAX, "[aa+bb,x]".len(), "/submit")
            .with_delimiters(b"[", b"]", b",")
            .with_max_group_len(4);
        let mut request_builder = create_no_compression_request_builder(encoder).await;

        // The group of four doesn't fit in an empty payload, and half of it does.
        let mut inputs = queue(&["aa", "bb", "cc", "dd"]);
        assert_eq!(request_builder.encode_group(&mut inputs).await.unwrap(), ["aa", "bb"]);
        // The rest doesn't fit after it, and must wait for a flush as a whole.
        assert!(request_builder.encode_group(&mut inputs).await.unwrap().is_empty());
        assert_eq!(inputs, ["cc", "dd"]);
        assert_eq!(flush_bodies(&mut request_builder).await, ["[aa+bb]"]);
        assert_eq!(request_builder.encode_group(&mut inputs).await.unwrap(), ["cc", "dd"]);
        assert_eq!(flush_bodies(&mut request_builder).await, ["[cc+dd]"]);
    }

    #[tokio::test]
    async fn encode_group_removes_only_the_input_that_fails() {
        // The third input fails to encode, or is over the uncompressed size limit by itself.
        let large_input = "x".repeat(32);
        for failing_input in [FAILING_INPUT, large_input.as_str()] {
            let encoder = TestEncoder::new(usize::MAX, 16, "/submit").with_max_group_len(8);
            let mut request_builder = create_no_compression_request_builder(encoder).await;

            let mut inputs = queue(&["a", "b", failing_input, "c", "d"]);
            let mut encoded = Vec::new();
            let mut failures = 0;
            while !inputs.is_empty() {
                match request_builder.encode_group(&mut inputs).await {
                    Ok(group) => encoded.extend_from_slice(group),
                    Err(_) => failures += 1,
                }
            }
            assert_eq!(encoded, ["a", "b", "c", "d"], "{failing_input}");
            assert_eq!(failures, 1, "{failing_input}");
            assert_eq!(flush_bodies(&mut request_builder).await, ["a+bc+d"], "{failing_input}");
        }
    }

    #[tokio::test]
    async fn split_replays_inputs_in_groups() {
        let encoder = TestEncoder::new(usize::MAX, usize::MAX, "/submit")
            .with_delimiters(b"[", b"]", b",")
            .with_max_group_len(3);
        let mut request_builder = create_no_compression_request_builder(encoder).await;
        let mut inputs = queue(&["a", "b", "c", "d", "e", "f", "g", "h"]);
        while !inputs.is_empty() {
            request_builder.encode_group(&mut inputs).await.unwrap();
        }

        // The split comes in the middle of the second group, so each half groups its own inputs again.
        request_builder.set_custom_len_limits(usize::MAX, "[a+b+c,d]".len());
        assert_eq!(flush_bodies(&mut request_builder).await, ["[a+b+c,d]", "[e+f+g,h]"]);
    }
}
