//! Compile-time layout derivation for the symbol table.
//!
//! This module has no dependency on any sibling module. Every bit width, chunk bound, capacity limit, filter size, and
//! hash shift derives at compile time. The inputs are three ABI sizes ([`RECORD_ALIGN`], [`HEADER_BYTES`],
//! [`WITNESS_SLOT_BYTES`]), the 32-bit ID width, and [`PARAMS`]. Changing an input in [`PARAMS`] recomputes every
//! constant and checks every invariant at compile time.

use std::{mem, sync::atomic::AtomicU64};

/// Alignment of every stored record, in bytes.
///
/// The `storage` module asserts at compile time that `Record` matches this alignment.
pub(super) const RECORD_ALIGN: usize = 4;

/// Size of a record header (4-byte atomic reference count and 4-byte length), in bytes.
///
/// The `storage` module asserts at compile time that `Record` matches this size.
pub(super) const HEADER_BYTES: usize = 8;

/// Size of one thread-local witness fingerprint slot, in bytes.
///
/// The `witness` module asserts at compile time that `Witness` matches this size.
pub(super) const WITNESS_SLOT_BYTES: usize = 8;

/// Number of top hash bits that HashBrown reserves for its per-entry SIMD control tag.
const HASH_CONTROL_TAG_BITS: u32 = 7;

/// Primary design inputs that determine the table's bit layout and sizing.
///
/// [`TableLayout::derive`] turns these six inputs into all derived bit widths, masks, capacity bounds, and filter
/// dimensions at compile time.
pub(super) struct TableParams {
    /// Number of independent lock and storage partitions. Must be a power of two. Together with `chunk_bytes`, must
    /// leave at most 16 chunk-index bits inside the 32-bit ID.
    pub(super) shards: usize,

    /// Size of one record chunk, in bytes. Must be a power-of-two multiple of [`RECORD_ALIGN`] with at most `u16::MAX`
    /// 4-byte units.
    pub(super) chunk_bytes: usize,

    /// Maximum length of an admitted string, in bytes. Its padded record must fit inside `chunk_bytes`.
    pub(super) max_symbol_bytes: usize,

    /// Per-thread memory budget for the two-hit witness array, in bytes. Must be a multiple of [`WITNESS_SLOT_BYTES`]
    /// with a power-of-two slot count.
    pub(super) witness_bytes_per_thread: usize,

    /// Per-shard inline memory budget for the bloom filter, in bytes. Must be a multiple of 8 bytes with a
    /// power-of-two word count whose index bits stay below the shard-selection bits.
    pub(super) filter_bytes_per_shard: usize,

    /// Minimum removals between two rebuilds of a shard's bloom filter. Must be nonzero.
    pub(super) min_filter_refresh_removals: usize,
}

/// The chosen parameters for the symbol table.
///
/// Sixteen shards spread write-lock contention while keeping the inline bloom filters to 8 KiB total. A 16 KiB chunk
/// keeps cold-start memory small while leaving 16 chunk-index bits (1 GiB per shard, 16 GiB total) in a 32-bit ID.
const PARAMS: TableParams = TableParams {
    shards: 16,
    chunk_bytes: 16 * 1024,
    max_symbol_bytes: 256,
    witness_bytes_per_thread: 64 * 1024,
    filter_bytes_per_shard: 512,
    min_filter_refresh_removals: 64,
};

/// Compile-time layout derived from [`TableParams`] and the 32-bit public ID width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TableLayout {
    pub(super) shard_bits: u32,
    shard_count: usize,
    pub(super) chunk_unit_bits: u32,
    chunk_units: usize,
    chunk_bytes: usize,
    pub(super) chunk_index_bits: u32,
    pub(super) max_shard_bytes: usize,
    pub(super) max_table_units: u64,
    max_symbol_bytes: usize,
    pub(super) witness_count: usize,
    pub(super) filter_words: usize,
    min_filter_refresh_removals: usize,
}

impl TableLayout {
    /// Derives all layout constants from `params` and checks every invariant at compile time.
    pub(super) const fn derive(params: TableParams) -> Self {
        assert!(params.shards.is_power_of_two());
        let shard_bits = params.shards.trailing_zeros();
        assert!(shard_bits < u32::BITS);

        assert!(params.chunk_bytes.is_multiple_of(RECORD_ALIGN));
        let chunk_units = params.chunk_bytes / RECORD_ALIGN;
        assert!(chunk_units.is_power_of_two());
        assert!(chunk_units <= u16::MAX as usize);
        let chunk_unit_bits = chunk_units.trailing_zeros();

        let local_bits = u32::BITS - shard_bits;
        assert!(chunk_unit_bits < local_bits);
        let chunk_index_bits = local_bits - chunk_unit_bits;
        assert!(chunk_index_bits <= u16::BITS);

        let max_chunks_per_shard = 1usize << chunk_index_bits;
        let max_shard_bytes = max_chunks_per_shard * params.chunk_bytes;
        let max_table_units = ((max_shard_bytes / RECORD_ALIGN) as u64) * (params.shards as u64);

        let max_record_bytes = (HEADER_BYTES + params.max_symbol_bytes).next_multiple_of(RECORD_ALIGN);
        assert!(max_record_bytes <= params.chunk_bytes);

        assert!(params.witness_bytes_per_thread.is_multiple_of(WITNESS_SLOT_BYTES));
        let witness_count = params.witness_bytes_per_thread / WITNESS_SLOT_BYTES;
        assert!(witness_count.is_power_of_two());
        assert!(witness_count.trailing_zeros() <= u64::BITS - shard_bits);

        let filter_word_bytes = mem::size_of::<AtomicU64>();
        assert!(params.filter_bytes_per_shard.is_multiple_of(filter_word_bytes));
        let filter_words = params.filter_bytes_per_shard / filter_word_bytes;
        assert!(filter_words.is_power_of_two());
        assert!(32 + filter_words.trailing_zeros() <= u64::BITS - shard_bits);
        assert!(params.min_filter_refresh_removals > 0);

        // Rotating right by `HASH_CONTROL_TAG_BITS` moves the top `shard_bits` right below the 7-bit HashBrown control
        // tag. Confirm enough low bits remain free for any bucket count this shard can hold.
        let free_bucket_bits = u64::BITS - HASH_CONTROL_TAG_BITS - shard_bits;
        assert!(free_bucket_bits >= local_bits);

        Self {
            shard_bits,
            shard_count: params.shards,
            chunk_unit_bits,
            chunk_units,
            chunk_bytes: params.chunk_bytes,
            chunk_index_bits,
            max_shard_bytes,
            max_table_units,
            max_symbol_bytes: params.max_symbol_bytes,
            witness_count,
            filter_words,
            min_filter_refresh_removals: params.min_filter_refresh_removals,
        }
    }
}

/// The compile-time layout derived from [`PARAMS`].
pub(super) const LAYOUT: TableLayout = TableLayout::derive(PARAMS);

/// Number of ID and hash bits that select a shard (4 bits for 16 shards).
pub(super) const SHARD_BITS: u32 = LAYOUT.shard_bits;

/// Number of shards in each table (16).
pub(super) const SHARD_COUNT: usize = LAYOUT.shard_count;

/// Number of address bits for a record's 4-byte unit offset inside its chunk (12 bits).
pub(super) const CHUNK_UNIT_BITS: u32 = LAYOUT.chunk_unit_bits;

/// Number of 4-byte units in one full chunk (4,096).
pub(super) const CHUNK_UNITS: usize = LAYOUT.chunk_units;

/// Number of usable record bytes in one full chunk (16 KiB).
pub(super) const CHUNK_BYTES: usize = LAYOUT.chunk_bytes;

/// Number of address bits that select a chunk within one shard (16 bits).
pub(super) const CHUNK_INDEX_BITS: u32 = LAYOUT.chunk_index_bits;

/// Maximum total capacity across all shards, in 4-byte units (16 GiB of record bytes).
pub(super) const MAX_TABLE_UNITS: u64 = LAYOUT.max_table_units;

/// Number of witness slots per interning thread (8,192 slots, 64 KiB).
pub(super) const WITNESS_COUNT: usize = LAYOUT.witness_count;

/// Maximum length of an admitted string, in bytes (256).
pub(super) const MAX_SYMBOL_BYTES: usize = LAYOUT.max_symbol_bytes;

/// Number of 64-bit words in each shard's inline bloom filter (64 words, 512 bytes).
pub(super) const FILTER_WORDS: usize = LAYOUT.filter_words;

/// Minimum number of removals between two rebuilds of a shard's bloom filter (64).
pub(super) const MIN_FILTER_REFRESH_REMOVALS: usize = LAYOUT.min_filter_refresh_removals;

/// Rotates a string hash right by [`HASH_CONTROL_TAG_BITS`] for the per-shard hash index.
///
/// Within one shard, the top [`SHARD_BITS`] of the raw hash are constant. HashBrown uses the top 7 bits of a hash as
/// its SIMD control tag and the low bits as the bucket index. Rotating right by 7 moves the shard bits into bits 53 to
/// 56. Both the 7-bit control tag and the low 53 bucket-index bits stay uniformly distributed.
#[inline]
pub(super) fn table_hash(hash: u64) -> u64 {
    hash.rotate_right(HASH_CONTROL_TAG_BITS)
}
