//! A sharded, bounded symbol table with two-hit admission and 4-byte IDs.
//!
//! [`SymbolTable`] stores recurring strings once and hands out an owned reference for each admission. An owned
//! reference is either a [`Symbol`] handle or a raw `u32` ID from [`Symbol::into_id`]. The caller later passes a raw
//! ID to the unsafe [`SymbolTable::release`]. Callers that pack many tags into one allocation store these 4-byte IDs
//! instead of 24-byte `MetaString` handles. [`GenericMapInterner`](super::GenericMapInterner) keeps serving callers
//! that need self-contained handles and first-hit admission.
//!
//! # Architecture
//!
//! The design starts from the 4-byte ID and extends outward. Read the sections below in order: each builds on the
//! previous one.
//!
//! ## 1. Shards, chunks, records, and lock-free reads
//!
//! A [`SymbolTable`] splits its byte capacity across 16 independent shards so locks do not contend across the whole
//! table. Each shard allocates its 16 KiB chunks (`4,096` 4-byte units) on first use. Every chunk is a separate heap
//! allocation that stays in place until the table drops.
//!
//! Each string lives in one 4-byte-aligned record inside a chunk. A record starts with an 8-byte header holding a
//! 4-byte atomic reference count and a 4-byte length. UTF-8 bytes follow, then 0 to 3 padding bytes. A record is live
//! while its reference count is nonzero.
//!
//! A 32-bit ID encodes the shard, chunk, and unit offset directly:
//!
//! ```text
//! 31      28 27            12 11         0
//! ┏━━━━━━━━━┯━━━━━━━━━━━━━━━━┯━━━━━━━━━━━┓
//! ┃  shard  │  chunk index   │ unit off  ┃
//! ┃ (4 bits)│   (16 bits)    │ (12 bits) ┃
//! ┗━━━━━━━━━┷━━━━━━━━━━━━━━━━┷━━━━━━━━━━━┛
//! ```
//!
//! Because chunks never move and live records stay immutable, reading an ID takes no lock. The unsafe
//! [`SymbolTable::get_unchecked`] splits the ID, loads one atomic chunk pointer with `Acquire` ordering, and offsets
//! to the record header and string bytes. Sixteen chunk-index bits address up to 65,536 chunks per shard (1 GiB), so
//! the 16 shards hold at most 16 GiB.
//!
//! ## 2. Two-hit admission and the bloom filter
//!
//! One-off strings, such as unique IDs in tags, must not crowd out recurring strings. Each shard keeps a hash index
//! mapping string hashes to live record addresses. The index rotates each hash right by 7 bits so constant shard bits
//! stay out of bucket indices and HashBrown's 7-bit control tags.
//!
//! Each shard also keeps an inline 512-byte atomic bloom filter (called `resident`) summarizing its live strings. Each
//! interning thread allocates a 64 KiB witness array of 8,192 8-byte fingerprints on first miss and frees it on thread
//! exit. A fingerprint mixes a string's hash with the table's unique ID.
//!
//! [`SymbolTable::try_intern`] hashes a candidate string once into a 64-bit value and checks three stages:
//!
//! 1. **Shard selection (hash bits 60 to 63):** picks one of the 16 shards.
//! 2. **Bloom filter:** hash bits 32 to 37 select the word, and bits 0 to 5 and 16 to 21 select one or two flag bits
//!    in that word. If any flag bit is clear, the string is absent and the lookup skips the shard lock. If all flag
//!    bits are set, the thread takes the shard read lock, probes the hash index, and increments the reference count on
//!    a hit.
//! 3. **Thread-local witness (hash bits 0 to 12):** if the string is absent, the thread checks its witness slot. A
//!    first sighting writes its fingerprint and returns `None` without taking a write lock. A second sighting in the
//!    same thread matches the fingerprint, takes the shard write lock, and admits the string.
//!
//! Callers keep the first sighting of a recurring string themselves, because the table does not admit it yet. A string
//! that alternates across threads, or collides in a witness slot, can need extra sightings. Strings longer than 256
//! bytes never enter the table.
//!
//! ## 3. Allocation, tail reuse, and reclamation
//!
//! Under its write lock, each shard allocates space from two structures:
//!
//! - **Bump cursor:** hands out consecutive units from the active chunk (bump allocation). It holds one of three
//!   states: `Unallocated` (the next chunk pointer is still null), `Active` (the chunk receiving bump allocations), or
//!   `Exhausted` (no bump space remains). The unused units at the end of an `Active` chunk form its tail.
//! - **Free set:** a `BTreeSet` of 6-byte chunk-scoped spans (`chunk`, `unit`, `units`) holding released records and
//!   moved chunk tails. Because every span carries its chunk index, spans from different chunks never merge.
//!
//! Allocation first searches the free set for a span that fits, returning any leftover units to the free set.
//! Otherwise, it bumps from the active chunk. A record never crosses a chunk boundary. When the active tail is too
//! small, the shard checks for a released span right before the tail. If that span and the tail fit the record
//! together, allocation reuses them both. Otherwise, if the next chunk can hold the record, the shard spills (moves)
//! the tail into the free set and allocates the next chunk. If not, the cursor stays unchanged so smaller future
//! strings can still use the tail.
//!
//! Releasing an owned reference decrements the atomic count lock-free while the count is greater than 1. Only a count
//! of 1 takes the shard write lock. If the count then drops to zero, the shard removes the record from its hash index.
//! It merges the record's span into the free set in `O(log F)` time, where `F` is the number of free spans. Once
//! enough removals accumulate, the shard rebuilds its bloom filter from live entries. Freed IDs can be reused by later
//! admissions, while chunks stay allocated until the table drops.
//!
//! ## 4. Memory and density
//!
//! The point of the layout is high handle density without wasted chunk space:
//!
//! - **Handle density:** A packed context stores one 4-byte `u32` ID per tag instead of a 24-byte `MetaString` (6x
//!   smaller per tag occurrence).
//! - **Zero chunk-gap waste:** Chunks allocate tightly at 16 KiB (or the final partial shard length) with no unbacked
//!   gaps between chunks. Records pack back-to-back at 4-byte alignment, using `8 + len + (0..=3)` bytes per live
//!   string. Leftover tails move into `FreeSpans` (6 bytes per span) so smaller strings pack into them. A released
//!   span right before the active tail combines with that tail in place instead of spilling a new chunk.
//! - **Per-symbol index overhead:** Each live string adds one 4-byte `Addr` and one 1-byte control tag to
//!   `HashTable<Addr>`, or about 4.6 bytes at 87.5% load.
//! - **Fixed and lazy overhead:** Each table keeps 8 KiB of inline `resident` filters (`16 * 512` bytes) and 8 bytes
//!   per 16 KiB chunk in its chunk pointer directory (4 KiB for an 8 MiB budget, or 0.05%). Empty tables allocate 0
//!   bytes of chunks; touching all 16 shards allocates at most 256 KiB of chunks, which stay allocated until drop.
//!   Each interning thread lazily allocates one 64 KiB witness array on its first miss and frees it on exit.
//! - **Bit budget:** `4` shard bits and `12` in-chunk 4-byte unit bits (`4,096 * 4 = 16 KiB`) leave `16` chunk-index
//!   bits (`65,536 * 16 KiB = 1 GiB` per shard, `16 GiB` across 16 shards).
//!
//! # Submodules
//!
//! Submodules live under `symbols/`:
//!
//! - `storage`: `Record`, `Addr`, `FreeSpan`, `FreeSpans`, and `BumpCursor`.
//! - `witness`: thread-local `Witness` table for two-hit admission.
//! - `shard`: one `Shard` partition combining chunks, bloom filter, hash index, and allocator; depends on `storage`.
//! - `tests`: property-based and concurrency tests (under `#[cfg(test)]`).

use std::{
    array,
    hash::BuildHasher,
    mem,
    ops::Deref,
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
};

use foldhash::fast::RandomState;

mod storage;
use self::storage::{Addr, FreeSpan, Record};

mod witness;
use self::witness::{next_table_id, Witness};

mod shard;
use self::shard::Shard;

#[cfg(test)]
mod tests;

/// Alignment of every stored record, in bytes.
const RECORD_ALIGN: usize = 4;

/// Size of a record header (4-byte atomic reference count and 4-byte length), in bytes.
const HEADER_BYTES: usize = 8;

/// Number of ID and hash bits that select a shard (4 bits for 16 shards).
const SHARD_BITS: u32 = 4;

/// Number of shards in each table (16).
const SHARD_COUNT: usize = 1 << SHARD_BITS;

/// Number of address bits for a record's 4-byte unit offset inside its chunk (12 bits).
const CHUNK_UNIT_BITS: u32 = 12;

/// Number of 4-byte units in one full chunk (4,096).
const CHUNK_UNITS: usize = 1 << CHUNK_UNIT_BITS;

/// Number of usable record bytes in one full chunk (16 KiB).
const CHUNK_BYTES: usize = CHUNK_UNITS * RECORD_ALIGN;

/// Remaining bits of the 32-bit ID address chunks within one shard (16 bits).
const CHUNK_INDEX_BITS: u32 = u32::BITS - SHARD_BITS - CHUNK_UNIT_BITS;

/// Maximum record bytes in one shard (1 GiB).
const MAX_SHARD_BYTES: usize = (1usize << CHUNK_INDEX_BITS) * CHUNK_BYTES;

/// Maximum total capacity across all shards, in 4-byte units (16 GiB of record bytes).
const MAX_TABLE_UNITS: u64 = ((MAX_SHARD_BYTES / RECORD_ALIGN) as u64) * (SHARD_COUNT as u64);

/// Maximum length of an admitted string, in bytes (256).
const MAX_SYMBOL_BYTES: usize = 256;

/// Number of 8-byte witness slots per interning thread (8,192 slots, 64 KiB).
const WITNESS_COUNT: usize = 8 * 1024;

/// Number of 64-bit words in each shard's inline bloom filter (64 words, 512 bytes).
const FILTER_WORDS: usize = 64;

/// Minimum number of removals between two rebuilds of a shard's bloom filter.
const MIN_FILTER_REFRESH_REMOVALS: usize = 64;

/// Number of top hash bits that HashBrown reserves for its per-entry SIMD control tag.
const HASH_CONTROL_TAG_BITS: u32 = 7;

const _: () = {
    assert!(SHARD_BITS < u32::BITS);
    assert!(CHUNK_UNITS <= u16::MAX as usize);
    assert!(CHUNK_INDEX_BITS <= u16::BITS);
    assert!((HEADER_BYTES + MAX_SYMBOL_BYTES).next_multiple_of(RECORD_ALIGN) <= CHUNK_BYTES);
    assert!(WITNESS_COUNT.is_power_of_two());
    assert!(WITNESS_COUNT.trailing_zeros() <= u64::BITS - SHARD_BITS);
    assert!(FILTER_WORDS.is_power_of_two());
    assert!(mem::size_of::<AtomicU64>() == 8);
    assert!(32 + FILTER_WORDS.trailing_zeros() <= u64::BITS - SHARD_BITS);
    assert!(MIN_FILTER_REFRESH_REMOVALS > 0);
    assert!(u64::BITS - HASH_CONTROL_TAG_BITS - SHARD_BITS >= u32::BITS - SHARD_BITS);
};

/// Rotates a string hash right by [`HASH_CONTROL_TAG_BITS`] for the per-shard hash index.
///
/// Within one shard, the top [`SHARD_BITS`] of the raw hash are constant. HashBrown uses the top 7 bits of a hash as
/// its SIMD control tag and the low bits as the bucket index. Rotating right by 7 moves the shard bits into bits 53 to
/// 56. Both the 7-bit control tag and the low 53 bucket-index bits stay uniformly distributed.
#[inline]
fn table_hash(hash: u64) -> u64 {
    hash.rotate_right(HASH_CONTROL_TAG_BITS)
}

/// A bounded string table with two-hit admission and lock-free ID reads.
///
/// IDs stay stable while a reference is live. After the last reference drops, later admissions can reuse the storage
/// and ID. Admission requires two sightings in the same thread before another string overwrites the witness slot.
/// Strings longer than 256 bytes stay out of the table.
///
/// # Design
///
/// `SymbolTable` is `Send` and `Sync` through its fields. Shard locks guard index, cursor, and free-set changes.
/// Record headers use atomic reference counts, and chunk pointers and bloom-filter words are atomics.
///
/// # Missing
///
/// Searching the free set on admission scans linearly in the number of free spans (`O(F)`) so the table avoids a
/// second index. Heavy fragmentation can slow admission when many small spans are not adjacent.
pub struct SymbolTable {
    /// Unique ID mixed into thread-local witness fingerprints to isolate tables on the same thread.
    table_id: usize,

    /// Per-table random hasher driving shard selection, filtering, indexing, and witnesses.
    hasher: RandomState,

    /// Independent partitions of this table.
    shards: [Shard; SHARD_COUNT],
}

impl SymbolTable {
    /// Creates a table with at most `capacity` bytes of string records, distributed across 16 shards.
    ///
    /// The table rounds `capacity` down to a multiple of 4 and clamps it to 16 GiB. Each shard gets an equal part, and
    /// the first shards get the remainder. Because a record needs at least 8 bytes, any `capacity` below 68 bytes
    /// gives every shard at most 4 bytes and rejects every string.
    ///
    /// Construction allocates each shard's chunk-pointer array (8 bytes per 16 KiB chunk on 64-bit targets). Each
    /// shard stores its 512-byte `resident` filter inline. The table allocates record chunks on demand. Index and
    /// filter storage do not count toward `capacity`.
    pub fn new(capacity: usize) -> Self {
        let units = ((capacity / RECORD_ALIGN) as u64).min(MAX_TABLE_UNITS) as usize;
        Self {
            table_id: next_table_id(),
            hasher: RandomState::default(),
            shards: array::from_fn(|i| {
                Shard::new((units / SHARD_COUNT + usize::from(i < units % SHARD_COUNT)) * RECORD_ALIGN)
            }),
        }
    }

    /// Returns the number of live symbols.
    ///
    /// # Panics
    ///
    /// Panics if a shard lock is poisoned.
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|shard| shard.state.read().unwrap().entries.len())
            .sum()
    }

    /// Returns `true` if the table has no live symbols.
    ///
    /// # Panics
    ///
    /// Panics if a shard lock is poisoned.
    pub fn is_empty(&self) -> bool {
        self.shards
            .iter()
            .all(|shard| shard.state.read().unwrap().entries.is_empty())
    }

    /// Returns the number of bytes occupied by live records, including their headers and padding.
    ///
    /// # Panics
    ///
    /// Panics if a shard lock is poisoned.
    pub fn len_bytes(&self) -> usize {
        self.shards.iter().map(|shard| shard.state.read().unwrap().used).sum()
    }

    /// Returns the capacity of the table in record bytes.
    pub fn capacity_bytes(&self) -> usize {
        self.shards.iter().map(|shard| shard.capacity).sum()
    }

    /// Splits a public ID into its shard and shard-local [`Addr`].
    #[inline]
    fn split_id(&self, id: u32) -> (&Shard, Addr) {
        let shard = &self.shards[(id >> (32 - SHARD_BITS)) as usize];
        (shard, Addr::from_id(id))
    }

    /// Returns the existing symbol, or admits the string on its second sighting in the current thread if space
    /// permits.
    ///
    /// Returns `None` in these cases:
    ///
    /// - `value` is longer than 256 bytes.
    /// - The table has no symbol for `value`, and this is not a repeat sighting in the current thread.
    /// - The shard has no space for a new record.
    ///
    /// A first observation never takes a shard write lock. It takes a read lock only if the `resident` filter reports
    /// a possible match.
    ///
    /// # Panics
    ///
    /// Panics if the shard lock is poisoned.
    pub fn try_intern(&self, value: &str) -> Option<Symbol<'_>> {
        if value.len() > MAX_SYMBOL_BYTES {
            return None;
        }
        let hash = self.hasher.hash_one(value);
        let shard_index = (hash >> (64 - SHARD_BITS)) as usize;
        let shard = &self.shards[shard_index];
        let size = Record::allocation_size(value.len());
        if size > shard.capacity {
            return None;
        }
        let (index, bits) = Shard::filter_location(hash);
        let filter = &shard.resident[index];
        let index_hash = table_hash(hash);
        let matches = |addr: &Addr| {
            // SAFETY: The shard lock keeps all indexed records live during lookup.
            unsafe { Record::value(shard.record(*addr)) == value }
        };
        if filter.load(Ordering::Acquire) & bits == bits {
            let state = shard.state.read().unwrap();
            if let Some(&addr) = state.entries.find(index_hash, matches) {
                // SAFETY: The shard read lock prevents the record's last reference from dropping.
                unsafe { shard.retain(addr) };
                return Some(Symbol {
                    table: self,
                    id: addr.into_id(shard_index),
                });
            }
        }
        if !Witness::seen(self.table_id, hash) {
            return None;
        }

        let mut state = shard.state.write().unwrap();
        if let Some(&addr) = state.entries.find(index_hash, matches) {
            // SAFETY: The shard write lock prevents the record's last reference from dropping.
            unsafe { shard.retain(addr) };
            return Some(Symbol {
                table: self,
                id: addr.into_id(shard_index),
            });
        }
        let units = (size / RECORD_ALIGN) as u16;
        let addr = shard.reserve(&mut state, units)?;
        // SAFETY: `reserve` allocated the chunk and reserved `units` aligned units under the write lock.
        let record = unsafe { shard.record(addr) };
        // SAFETY: This range is reserved under the write lock, aligned, and large enough for the value.
        unsafe {
            record.write(Record {
                refs: AtomicU32::new(1),
                len: value.len() as u32,
            });
            record
                .add(1)
                .cast::<u8>()
                .copy_from_nonoverlapping(value.as_ptr(), value.len());
        }
        state.entries.insert_unique(index_hash, addr, |&addr| {
            // SAFETY: Only live records are in the index.
            table_hash(self.hasher.hash_one(unsafe { Record::value(shard.record(addr)) }))
        });
        state.used += size;
        filter.fetch_or(bits, Ordering::Release);
        Some(Symbol {
            table: self,
            id: addr.into_id(shard_index),
        })
    }

    /// Borrows a string by ID without taking a lock.
    ///
    /// # Safety
    ///
    /// `id` must belong to this table, and an owned reference must remain live for the entire returned borrow.
    #[inline]
    pub unsafe fn get_unchecked(&self, id: u32) -> &str {
        let (shard, addr) = self.split_id(id);
        // SAFETY: The caller's live reference keeps the record initialized and in place for the borrow.
        unsafe { Record::value(shard.record(addr)) }
    }

    /// Adds one owned reference to a live ID.
    ///
    /// The count uses a `Relaxed` increment, because the caller already holds a live reference. The process aborts if
    /// the count would exceed `i32::MAX`.
    ///
    /// # Safety
    ///
    /// `id` must have a live reference in this table for the duration of the call. Release the new reference once.
    #[inline]
    pub unsafe fn retain(&self, id: u32) {
        let (shard, addr) = self.split_id(id);
        // SAFETY: The caller's live reference keeps the record header initialized.
        unsafe { shard.retain(addr) };
    }

    /// Releases one owned reference to an ID.
    ///
    /// The release follows this protocol:
    ///
    /// 1. If the count is greater than 1, a `Release` compare-and-swap loop decrements it and returns. This fast path
    ///    takes no lock. The `Release` ordering orders the caller's earlier reads before any later reuse.
    /// 2. If the count is 1, this method takes the shard write lock. A concurrent `try_intern` can still raise the
    ///    count while this thread waits, because lookups retain under the read lock.
    /// 3. Under the lock, an `AcqRel` decrement runs. If the old count is not 1, a concurrent `try_intern` retained
    ///    the record during the wait, and this method returns.
    /// 4. If the count reaches zero, this thread frees the record. It removes the record from the index, subtracts its
    ///    size from `used`, and merges its span into the free set.
    /// 5. The removal counts toward the next rebuild of the `resident` filter.
    ///
    /// Lookups and admissions find and retain records only under the shard lock, so no lookup can retain a record
    /// after its count reaches zero. Freed spans return to the free set and never to the allocator. Later admissions
    /// can overwrite them.
    ///
    /// # Safety
    ///
    /// The caller must own a reference to `id` in this table, and must not use borrows that depend on it afterwards.
    ///
    /// # Panics
    ///
    /// Panics if the shard lock is poisoned.
    pub unsafe fn release(&self, id: u32) {
        let (shard, addr) = self.split_id(id);
        // SAFETY: The caller's reference keeps the chunk allocated and the record header initialized until the count
        // reaches zero.
        let record = unsafe { shard.record(addr) };
        // SAFETY: The caller's reference keeps the record header initialized until the count reaches zero.
        let refs = unsafe { &(*record).refs };
        // Only a count of 1 needs the shard lock. Only the write-locked decrement can reach zero.
        if refs
            .fetch_update(Ordering::Release, Ordering::Relaxed, |n| (n > 1).then(|| n - 1))
            .is_ok()
        {
            return;
        }
        let mut state = shard.state.write().unwrap();
        if refs.fetch_sub(1, Ordering::AcqRel) != 1 {
            return;
        }
        // SAFETY: The write lock is held and the record is still in the index, so its bytes are live.
        let value = unsafe { Record::value(record) };
        let hash = self.hasher.hash_one(value);
        let size = Record::allocation_size(value.len());
        let units = (size / RECORD_ALIGN) as u16;
        state
            .entries
            .find_entry(table_hash(hash), |entry| *entry == addr)
            .expect("live record is in the shard index under its own hash")
            .remove();
        debug_assert!(state.used >= size);
        state.used -= size;
        state
            .free
            .insert(FreeSpan::new(addr.chunk_u16(), addr.unit_u16(), units));
        shard.refresh_filter(&mut state, &self.hasher);
    }
}

/// An owned reference to an interned symbol, tied to the lifetime of its [`SymbolTable`].
///
/// Cloning a symbol adds a reference, and dropping it releases one. The symbol dereferences to its string without a
/// lock.
pub struct Symbol<'a> {
    /// The table that owns the record.
    table: &'a SymbolTable,

    /// The ID of the record in `table`.
    id: u32,
}

impl Symbol<'_> {
    /// Returns the ID of this symbol in its table.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Transfers this reference to a raw ID.
    ///
    /// The symbol does not release its reference, so the caller owns one reference to the ID. Call the unsafe
    /// [`SymbolTable::release`] exactly once for it, on the same table. Until then, the unsafe
    /// [`SymbolTable::get_unchecked`] can borrow the string. A leaked ID keeps its record in the table until the table
    /// drops.
    ///
    /// ID `0` is valid (`shard 0, chunk 0, unit 0`). Do not use `0` as a sentinel value for an absent ID.
    pub fn into_id(self) -> u32 {
        let id = self.id;
        mem::forget(self);
        id
    }
}

impl Deref for Symbol<'_> {
    type Target = str;

    fn deref(&self) -> &str {
        // SAFETY: The reference owned by this symbol outlives the borrow.
        unsafe { self.table.get_unchecked(self.id) }
    }
}

impl Clone for Symbol<'_> {
    fn clone(&self) -> Self {
        // SAFETY: This symbol owns a live reference.
        unsafe { self.table.retain(self.id) };
        Self {
            table: self.table,
            id: self.id,
        }
    }
}

impl Drop for Symbol<'_> {
    fn drop(&mut self) {
        // SAFETY: This symbol owns the reference it releases.
        unsafe { self.table.release(self.id) };
    }
}
