use std::io::{self, Read as _};

use async_compression::{
    tokio::bufread::{GzipDecoder, Lz4Decoder, ZlibDecoder, ZstdDecoder},
    zstd::DParameter,
};
use bytes::Bytes;
use snafu::{ResultExt as _, Snafu};
use tokio::io::{AsyncRead, AsyncReadExt as _};

/// Decompression schemes supported by [`decompress`].
///
/// This type is separate from [`CompressionScheme`](super::CompressionScheme): a decoder takes no compression level,
/// and it reads formats that no compressor writes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecompressionScheme {
    /// Gzip.
    ///
    /// The data can hold several gzip members. The result is the members decompressed one after the other.
    Gzip,

    /// Zlib, as RFC 1950 specifies it.
    Zlib,

    /// Zstd.
    ///
    /// The data can hold several frames. The result is the frames decompressed one after the other. A frame that needs
    /// a window larger than 2^`window_log_max` bytes fails before the decoder allocates the window.
    Zstd {
        /// The base-2 logarithm of the largest window that the decoder accepts.
        window_log_max: u32,
    },

    /// The snappy block format.
    SnappyBlock,

    /// The snappy framing format.
    SnappyFramed,

    /// The LZ4 frame format.
    ///
    /// The decoder stops at the end of the first frame. Empty data decompresses to empty data.
    Lz4,
}

/// An error that makes [`decompress`] fail.
#[derive(Debug, Snafu)]
#[snafu(context(suffix(false)))]
pub enum DecompressError {
    /// The decompressed data is larger than the limit.
    #[snafu(display("decompressed data exceeds the limit of {limit} bytes"))]
    TooLarge {
        /// The limit, in bytes.
        limit: usize,
    },

    /// The compressed data declares a decompressed length that is larger than the limit.
    #[snafu(display(
        "compressed data declares {length} decompressed bytes, which exceeds the limit of {limit} bytes"
    ))]
    DeclaredTooLarge {
        /// The decompressed length that the data declares, in bytes.
        length: usize,

        /// The limit, in bytes.
        limit: usize,
    },

    /// The compressed data isn't valid for the scheme.
    #[snafu(display("{source}"))]
    Invalid {
        /// The error of the decoder.
        source: io::Error,
    },
}

/// Decompresses `compressed` with `scheme`.
///
/// The decoder stops as soon as it produces more than `limit` bytes, so the decompressed data never takes much more
/// than `limit` bytes of memory.
///
/// # Errors
///
/// If the decompressed data is larger than `limit` bytes, or if `compressed` isn't valid for `scheme`, an error is
/// returned.
pub async fn decompress(
    scheme: DecompressionScheme, compressed: &[u8], limit: usize,
) -> Result<Bytes, DecompressError> {
    let decompressed = match scheme {
        DecompressionScheme::Gzip => {
            let mut decoder = GzipDecoder::new(compressed);
            decoder.multiple_members(true);
            read_limited(decoder, limit).await?
        }
        DecompressionScheme::Zlib => read_limited(ZlibDecoder::new(compressed), limit).await?,
        DecompressionScheme::Zstd { window_log_max } => {
            let mut decoder = ZstdDecoder::with_params(compressed, &[DParameter::window_log_max(window_log_max)]);
            decoder.multiple_members(true);
            read_limited(decoder, limit).await?
        }
        DecompressionScheme::SnappyBlock => {
            // A block states its decompressed length up front, so check it before the decoder allocates the output.
            let length = snap::raw::decompress_len(compressed)
                .map_err(io::Error::from)
                .context(Invalid)?;
            if length > limit {
                return DeclaredTooLarge { length, limit }.fail();
            }
            snap::raw::Decoder::new()
                .decompress_vec(compressed)
                .map_err(io::Error::from)
                .context(Invalid)?
        }
        DecompressionScheme::SnappyFramed => {
            let mut decompressed = Vec::new();
            snap::read::FrameDecoder::new(compressed)
                .take(limit_with_excess(limit))
                .read_to_end(&mut decompressed)
                .context(Invalid)?;
            check_limit(decompressed, limit)?
        }
        // The LZ4 decoder fails on empty data, since it holds no frame. But empty data means an empty body.
        DecompressionScheme::Lz4 if compressed.is_empty() => Vec::new(),
        // Only the first frame is decoded, and trailing bytes are dropped. This is on purpose: it matches the
        // Collector's reader, `pierrec/lz4` v4.
        DecompressionScheme::Lz4 => read_limited(Lz4Decoder::new(compressed), limit).await?,
    };
    Ok(Bytes::from(decompressed))
}

/// Reads all of `decoder`, and fails as soon as it produces more than `limit` bytes.
///
/// The decoder fails if its data ends before the end of the stream, so this fails on truncated data.
async fn read_limited(decoder: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>, DecompressError> {
    let mut decompressed = Vec::new();
    decoder
        .take(limit_with_excess(limit))
        .read_to_end(&mut decompressed)
        .await
        .context(Invalid)?;
    check_limit(decompressed, limit)
}

/// Returns how many bytes to read from a decoder to know whether its output is larger than `limit` bytes.
fn limit_with_excess(limit: usize) -> u64 {
    (limit as u64).saturating_add(1)
}

fn check_limit(decompressed: Vec<u8>, limit: usize) -> Result<Vec<u8>, DecompressError> {
    if decompressed.len() > limit {
        return TooLarge { limit }.fail();
    }
    Ok(decompressed)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use async_compression::tokio::write::{GzipEncoder, Lz4Encoder, ZlibEncoder, ZstdEncoder};
    use async_compression::zstd::CParameter;
    use async_compression::Level;
    use tokio::io::{AsyncWrite, AsyncWriteExt as _};

    use super::*;

    const PAYLOAD: &[u8] = b"a request body, repeated: a request body, repeated: a request body";

    /// A window log that every test frame fits in.
    const WINDOW_LOG_MAX: u32 = 23;

    const ZSTD: DecompressionScheme = DecompressionScheme::Zstd {
        window_log_max: WINDOW_LOG_MAX,
    };

    async fn encode<W: AsyncWrite + Unpin>(mut encoder: W, data: &[u8]) -> W {
        encoder.write_all(data).await.unwrap();
        encoder.shutdown().await.unwrap();
        encoder
    }

    async fn gzip(data: &[u8]) -> Vec<u8> {
        encode(GzipEncoder::new(Vec::new()), data).await.into_inner()
    }

    async fn zlib(data: &[u8]) -> Vec<u8> {
        encode(ZlibEncoder::new(Vec::new()), data).await.into_inner()
    }

    async fn zstd(data: &[u8]) -> Vec<u8> {
        encode(ZstdEncoder::new(Vec::new()), data).await.into_inner()
    }

    /// Returns `data` in a zstd frame that declares a window of 2^`window_log` bytes.
    async fn zstd_with_window(data: &[u8], window_log: u32) -> Vec<u8> {
        let params = [CParameter::window_log(window_log), CParameter::content_size_flag(false)];
        encode(
            ZstdEncoder::with_quality_and_params(Vec::new(), Level::Default, &params),
            data,
        )
        .await
        .into_inner()
    }

    async fn lz4(data: &[u8]) -> Vec<u8> {
        encode(Lz4Encoder::new(Vec::new()), data).await.into_inner()
    }

    async fn snappy_block(data: &[u8]) -> Vec<u8> {
        snap::raw::Encoder::new().compress_vec(data).unwrap()
    }

    async fn snappy_framed(data: &[u8]) -> Vec<u8> {
        let mut encoder = snap::write::FrameEncoder::new(Vec::new());
        encoder.write_all(data).unwrap();
        encoder.into_inner().unwrap()
    }

    async fn compress(scheme: DecompressionScheme, data: &[u8]) -> Vec<u8> {
        match scheme {
            DecompressionScheme::Gzip => gzip(data).await,
            DecompressionScheme::Zlib => zlib(data).await,
            DecompressionScheme::Zstd { .. } => zstd(data).await,
            DecompressionScheme::SnappyBlock => snappy_block(data).await,
            DecompressionScheme::SnappyFramed => snappy_framed(data).await,
            DecompressionScheme::Lz4 => lz4(data).await,
        }
    }

    const SCHEMES: [DecompressionScheme; 6] = [
        DecompressionScheme::Gzip,
        DecompressionScheme::Zlib,
        ZSTD,
        DecompressionScheme::SnappyBlock,
        DecompressionScheme::SnappyFramed,
        DecompressionScheme::Lz4,
    ];

    #[tokio::test]
    async fn decompresses_each_scheme() {
        for scheme in SCHEMES {
            let compressed = compress(scheme, PAYLOAD).await;
            let decompressed = decompress(scheme, &compressed, 1024).await.unwrap();
            assert_eq!(decompressed, PAYLOAD, "{scheme:?}");
        }
    }

    #[tokio::test]
    async fn decompresses_each_gzip_member_and_zstd_frame() {
        for scheme in [DecompressionScheme::Gzip, ZSTD] {
            let mut compressed = compress(scheme, &PAYLOAD[..10]).await;
            compressed.extend(compress(scheme, &PAYLOAD[10..]).await);
            let decompressed = decompress(scheme, &compressed, 1024).await.unwrap();
            assert_eq!(decompressed, PAYLOAD, "{scheme:?}");
        }
    }

    #[tokio::test]
    async fn limits_the_decompressed_data() {
        const LIMIT: usize = 4096;

        for scheme in SCHEMES {
            let compressed = compress(scheme, &[7; LIMIT]).await;
            let decompressed = decompress(scheme, &compressed, LIMIT).await.unwrap();
            assert_eq!(decompressed, [7; LIMIT].as_slice(), "{scheme:?}");

            let compressed = compress(scheme, &[7; LIMIT + 1]).await;
            let error = decompress(scheme, &compressed, LIMIT).await.unwrap_err();
            if scheme == DecompressionScheme::SnappyBlock {
                assert!(
                    matches!(
                        error,
                        DecompressError::DeclaredTooLarge {
                            length: 4097,
                            limit: LIMIT
                        }
                    ),
                    "{scheme:?}: {error}"
                );
            } else {
                assert!(
                    matches!(error, DecompressError::TooLarge { limit: LIMIT }),
                    "{scheme:?}: {error}"
                );
            }
        }
    }

    #[tokio::test]
    async fn bounds_the_zstd_window() {
        // A frame that declares a 64 MiB window fails with an 8 MiB bound, before the decoder allocates the window. A
        // 64 MiB bound accepts the same frame.
        let compressed = zstd_with_window(PAYLOAD, 26).await;

        let error = decompress(DecompressionScheme::Zstd { window_log_max: 23 }, &compressed, 1024)
            .await
            .unwrap_err();
        assert!(matches!(error, DecompressError::Invalid { .. }), "{error}");

        let decompressed = decompress(DecompressionScheme::Zstd { window_log_max: 26 }, &compressed, 1024)
            .await
            .unwrap();
        assert_eq!(decompressed, PAYLOAD);
    }

    #[tokio::test]
    async fn rejects_data_that_does_not_decompress() {
        let mut corrupt_gzip = gzip(PAYLOAD).await;
        corrupt_gzip[12] ^= 0xff;
        let mut truncated_zlib = zlib(PAYLOAD).await;
        truncated_zlib.truncate(truncated_zlib.len() / 2);
        let mut truncated_zstd = zstd(PAYLOAD).await;
        truncated_zstd.truncate(truncated_zstd.len() / 2);
        let mut truncated_snappy_framed = snappy_framed(PAYLOAD).await;
        truncated_snappy_framed.truncate(truncated_snappy_framed.len() / 2);
        // A frame without its end mark, and a frame with only its magic number.
        let mut lz4_without_end_mark = lz4(PAYLOAD).await;
        lz4_without_end_mark.truncate(lz4_without_end_mark.len() - 4);
        let lz4_magic_number = lz4(PAYLOAD).await[..4].to_vec();

        let cases = [
            (DecompressionScheme::Gzip, corrupt_gzip),
            (DecompressionScheme::Gzip, Vec::new()),
            (DecompressionScheme::Zlib, truncated_zlib),
            (DecompressionScheme::Zlib, Vec::new()),
            (ZSTD, truncated_zstd),
            (ZSTD, Vec::new()),
            (DecompressionScheme::SnappyBlock, vec![0xff; 16]),
            (DecompressionScheme::SnappyBlock, Vec::new()),
            (DecompressionScheme::SnappyFramed, truncated_snappy_framed),
            (DecompressionScheme::Lz4, lz4_without_end_mark),
            (DecompressionScheme::Lz4, lz4_magic_number),
        ];
        for (scheme, compressed) in cases {
            let result = decompress(scheme, &compressed, 1024).await;
            assert!(
                matches!(result, Err(DecompressError::Invalid { .. })),
                "{scheme:?}, {compressed:?}: {result:?}"
            );
        }
    }

    #[tokio::test]
    async fn decompresses_empty_lz4_data_to_empty_data() {
        let decompressed = decompress(DecompressionScheme::Lz4, &[], 1024).await.unwrap();
        assert!(decompressed.is_empty());
    }
}
