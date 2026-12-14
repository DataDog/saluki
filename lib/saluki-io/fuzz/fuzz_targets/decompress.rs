#![no_main]

use futures::executor::block_on;
use libfuzzer_sys::fuzz_target;
use saluki_io::compression::{decompress, DecompressionScheme};

const LIMIT: usize = 4096;

const SCHEMES: [DecompressionScheme; 6] = [
    DecompressionScheme::Gzip,
    DecompressionScheme::Zlib,
    DecompressionScheme::Zstd { window_log_max: 20 },
    DecompressionScheme::SnappyBlock,
    DecompressionScheme::SnappyFramed,
    DecompressionScheme::Lz4,
];

fuzz_target!(|data: &[u8]| {
    for scheme in SCHEMES {
        // Decoding failures are expected and fine. When decoding works, the output must respect the limit.
        if let Ok(decompressed) = block_on(decompress(scheme, data, LIMIT)) {
            assert!(
                decompressed.len() <= LIMIT,
                "{scheme:?} produced {} bytes, over the limit of {LIMIT}",
                decompressed.len()
            );
        }
    }
});
