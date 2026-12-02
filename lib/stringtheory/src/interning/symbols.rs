//! A sharded, bounded symbol dictionary with two-hit admission and 4-byte IDs.
//!
//! [`SymbolTable`] stores recurring strings once and returns a `u32` ID for each one. Owners of an ID read the string
//! without a lock. Each record carries a reference count, and the last release returns its space to a per-shard free
//! list. A string enters the table only on its second sighting in the same thread, so one-off strings use no record
//! space.
//!
//! [`Symbol`] is the safe, owned handle for one reference. [`Symbol::into_id`] converts it into a raw ID for compact
//! storage, and the unsafe methods on [`SymbolTable`] manage raw IDs.

use std::{
    cell::{RefCell, UnsafeCell},
    collections::BTreeSet,
    hash::BuildHasher,
    mem,
    ops::Deref,
    ptr, slice, str,
    sync::{
        atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering},
        RwLock,
    },
};

use foldhash::fast::RandomState;
use hashbrown::HashTable;

/// The primary design inputs that determine [`SymbolTable`]'s bit layout and sizing.
///
/// [`TableLayout::derive`] computes every bit width, mask, capacity bound, and filter dimension from these inputs,
/// [`Record`], and the 32-bit public ID width at compile time.
struct TableParams {
    /// Number of independent lock and storage partitions. Must be a power of two.
    shards: usize,

    /// Size of one lazily allocated record chunk, in bytes. Must be a power-of-two multiple of `RECORD_ALIGN`.
    chunk_bytes: usize,

    /// Maximum length of an admitted string, in bytes.
    max_symbol_bytes: usize,

    /// Per-thread memory budget for the two-hit admission witness table, in bytes.
    witness_bytes_per_thread: usize,

    /// Per-shard inline memory budget for the `resident` bloom filter, in bytes.
    filter_bytes_per_shard: usize,

    /// Minimum removals between two rebuilds of a shard's `resident` filter.
    min_filter_refresh_removals: usize,
}

/// The chosen parameters for [`SymbolTable`].
///
/// Sixteen shards spread write-lock contention while keeping the inline bloom filter budget to 8 KiB total. A 16 KiB
/// chunk keeps cold-start memory low while leaving 16 chunk-index bits (1 GiB per shard, 16 GiB total) inside a
/// 32-bit ID.
const PARAMS: TableParams = TableParams {
    shards: 16,
    chunk_bytes: 16 * 1024,
    max_symbol_bytes: 256,
    witness_bytes_per_thread: 64 * 1024,
    filter_bytes_per_shard: 512,
    min_filter_refresh_removals: 64,
};

/// Compile-time layout derived from [`PARAMS`], [`Record`], and the 32-bit public ID width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TableLayout {
    shard_bits: u32,
    shard_count: usize,
    chunk_unit_bits: u32,
    chunk_units: usize,
    chunk_bytes: usize,
    chunk_index_bits: u32,
    max_shard_bytes: usize,
    max_table_units: u64,
    max_symbol_bytes: usize,
    witness_count: usize,
    filter_words: usize,
    min_filter_refresh_removals: usize,
    table_hash_rotate: u32,
}

impl TableLayout {
    /// Computes all derived layout constants from `params` and checks every layout invariant at compile time.
    const fn derive(params: TableParams) -> Self {
        const H2_TAG_BITS: u32 = 7;
        const MIN_FREE_BUCKET_BITS: u32 = 24;

        const {
            assert!(RECORD_ALIGN == 4);
            assert!(HEADER_BYTES == 8);
            // Keep the allocator types compact; `BumpCursor` adds no space over a `usize` bump offset on 64-bit
            // targets.
            assert!(mem::size_of::<Addr>() == 4);
            assert!(mem::size_of::<FreeSpan>() == 6);
            assert!(mem::size_of::<BumpCursor>() == 8);
        }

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

        let witness_slot_bytes = mem::size_of::<Witness>();
        assert!(params.witness_bytes_per_thread.is_multiple_of(witness_slot_bytes));
        let witness_count = params.witness_bytes_per_thread / witness_slot_bytes;
        assert!(witness_count.is_power_of_two());
        assert!(witness_count.trailing_zeros() <= u64::BITS - shard_bits);

        let filter_word_bytes = mem::size_of::<AtomicU64>();
        assert!(params.filter_bytes_per_shard.is_multiple_of(filter_word_bytes));
        let filter_words = params.filter_bytes_per_shard / filter_word_bytes;
        assert!(filter_words.is_power_of_two());
        assert!(32 + filter_words.trailing_zeros() <= u64::BITS - shard_bits);
        assert!(params.min_filter_refresh_removals > 0);

        // Rotate shard bits into `[MIN_FREE_BUCKET_BITS .. MIN_FREE_BUCKET_BITS + shard_bits)` so both low
        // bucket-index bits and the top seven control-tag bits stay free of constant shard bits.
        let table_hash_rotate = MIN_FREE_BUCKET_BITS + shard_bits;
        assert!(table_hash_rotate <= u64::BITS - H2_TAG_BITS);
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
            table_hash_rotate,
        }
    }
}

/// The alignment of every record, in bytes.
///
/// This is 4, the alignment of [`Record`]. Addresses measure offsets inside a chunk in 4-byte units.
const RECORD_ALIGN: usize = mem::align_of::<Record>();

/// The size of a record header, in bytes.
///
/// This is 8: a 4-byte reference count and a 4-byte length.
const HEADER_BYTES: usize = mem::size_of::<Record>();

/// The compile-time layout derived from [`PARAMS`].
const LAYOUT: TableLayout = TableLayout::derive(PARAMS);

/// The number of ID and hash bits that select a shard (4 bits for 16 shards).
const SHARD_BITS: u32 = LAYOUT.shard_bits;

/// The number of shards in each table (16).
const SHARD_COUNT: usize = LAYOUT.shard_count;

/// The number of address bits for a record's 4-byte unit offset inside its chunk (12 bits).
const CHUNK_UNIT_BITS: u32 = LAYOUT.chunk_unit_bits;

/// The number of 4-byte units in one full chunk (4,096).
const CHUNK_UNITS: usize = LAYOUT.chunk_units;

/// The number of usable record bytes in one full chunk (16 KiB).
///
/// A shard allocates each chunk on first use. A chunk never exceeds the shard capacity.
const CHUNK_BYTES: usize = LAYOUT.chunk_bytes;

/// The number of address bits that select a chunk within one shard (16 bits).
const CHUNK_INDEX_BITS: u32 = LAYOUT.chunk_index_bits;

/// The maximum total capacity across all shards, in 4-byte units (16 GiB).
const MAX_TABLE_UNITS: u64 = LAYOUT.max_table_units;

/// The number of witness slots in each thread (8,192 slots, 64 KiB per interning thread).
const WITNESS_COUNT: usize = LAYOUT.witness_count;

/// The maximum length of a string that the table admits, in bytes (256).
const MAX_SYMBOL_BYTES: usize = LAYOUT.max_symbol_bytes;

/// The number of 64-bit words in the `resident` filter of each shard (64 words, 512 bytes).
const FILTER_WORDS: usize = LAYOUT.filter_words;

/// The minimum number of removals between two rebuilds of a shard's `resident` filter (64).
///
/// A shard rebuilds its filter after the larger of half its live entries and 64 removals. This amortizes rebuild cost
/// when a shard holds few entries.
const MIN_FILTER_REFRESH_REMOVALS: usize = LAYOUT.min_filter_refresh_removals;

/// Rotates the hash left by `LAYOUT.table_hash_rotate` bits, moving shard bits into unused middle bits.
///
/// The rotation keeps the bucket-index bits and top seven control-tag bits free of constant shard bits below 2^24
/// buckets.
#[inline]
fn table_hash(hash: u64) -> u64 {
    hash.rotate_left(LAYOUT.table_hash_rotate)
}

/// The source of unique table IDs for witness slots.
///
/// A process never reuses a table ID. [`Witness::seen`] sets bit 0 of every fingerprint, so `0` always marks an empty
/// witness slot.
static NEXT_TABLE: AtomicUsize = AtomicUsize::new(1);

thread_local! {
    /// The witness slots of the current thread, shared by all tables and allocated on first use.
    static WITNESSES: RefCell<Box<[Witness]>> = RefCell::new(vec![Witness::EMPTY; WITNESS_COUNT].into_boxed_slice());
}

/// A 64-bit fingerprint of one first sighting in the current thread.
///
/// Bit 0 is always 1 for a populated slot, so `0` unambiguously marks an empty slot. Mixing the string hash with the
/// unique `table` ID keeps tables that share a thread from matching each other. Each slot stays 8 bytes.
#[derive(Clone, Copy)]
struct Witness(u64);

impl Witness {
    /// An empty slot that matches no sighting.
    const EMPTY: Self = Self(0);

    /// Returns `true` if the current thread saw the same `(table, hash)` fingerprint at the last use of its slot.
    ///
    /// Low hash bits 0 to 12 select the slot. On a miss, the method overwrites the slot with the new fingerprint and
    /// returns `false`. A hit leaves the slot as it is.
    fn seen(table: usize, hash: u64) -> bool {
        const TABLE_MIX: u64 = 0x9e37_79b9_7f4a_7c15;
        let fingerprint = (hash ^ (table as u64).wrapping_mul(TABLE_MIX)) | 1;
        WITNESSES.with_borrow_mut(|slots| {
            let slot = &mut slots[(hash as usize) & (WITNESS_COUNT - 1)];
            if slot.0 == fingerprint {
                return true;
            }
            slot.0 = fingerprint;
            false
        })
    }
}

/// The header of one string record in shard storage.
///
/// The string bytes follow the header directly. Padding rounds each record up to a multiple of `RECORD_ALIGN`, so the
/// next record starts aligned:
///
/// ```text
/// ┏━━━━━━━━━━━┯━━━━━━━━━━━┯━━━━━━━━━━━┯━━━━━━━━━━━━━┓
/// ┃  ref cnt  │  str len  │ str data  │   padding   ┃
/// ┃ (4 bytes) │ (4 bytes) │ (N bytes) │ (0-3 bytes) ┃
/// ┗━━━━━━━━━━━┷━━━━━━━━━━━┷━━━━━━━━━━━┷━━━━━━━━━━━━━┛
/// └─────── `Record` ──────┘
///    (4-byte alignment)
/// ```
#[repr(C)]
struct Record {
    /// The number of owned references to this record.
    ///
    /// The count reaches zero only on the final release, which then removes the record under the shard write lock.
    refs: AtomicU32,

    /// The length of the string data, in bytes.
    len: u32,
}

impl Record {
    /// Returns the number of bytes that a record for a string of `len` bytes uses, including header and padding.
    fn allocation_size(len: usize) -> usize {
        (HEADER_BYTES + len).next_multiple_of(RECORD_ALIGN)
    }

    /// Borrows the string data of a record.
    ///
    /// # Safety
    ///
    /// `record` must point to an initialized record with valid UTF-8 data. The record must stay live for `'a`. A caller
    /// meets this rule if it owns a reference to the record, or holds the shard lock while the record is in the index.
    unsafe fn value<'a>(record: *const Self) -> &'a str {
        // SAFETY: The caller guarantees the header and `len` trailing bytes are initialized and live. The table writes
        // only bytes from a `&str`, so the slice is valid UTF-8.
        unsafe {
            let bytes = slice::from_raw_parts(record.add(1).cast::<u8>(), (*record).len as usize);
            str::from_utf8_unchecked(bytes)
        }
    }
}

/// The shard-local address of a 4-byte-aligned record.
///
/// An `Addr` packs a 16-bit chunk index and a 12-bit 4-byte unit offset inside that chunk into the low 28 bits of a
/// `u32`:
///
/// ```text
/// 31      28 27            12 11         0
/// ┏━━━━━━━━━┯━━━━━━━━━━━━━━━━┯━━━━━━━━━━━┓
/// ┃    0    │  chunk index   │ unit off  ┃
/// ┃ (4 bits)│   (16 bits)    │ (12 bits) ┃
/// ┗━━━━━━━━━┷━━━━━━━━━━━━━━━━┷━━━━━━━━━━━┛
/// ```
///
/// The top 4 bits are always zero. [`Addr::into_id`] places the shard index in those top 4 bits to form a public ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
struct Addr(u32);

impl Addr {
    /// Mask for the low 12 unit-offset bits within one chunk.
    const UNIT_MASK: u32 = (1 << CHUNK_UNIT_BITS) - 1;

    /// Mask for the low 28 shard-local address bits inside a public ID.
    const LOCAL_MASK: u32 = (1 << (32 - SHARD_BITS)) - 1;

    /// Packs a chunk index and an in-chunk unit offset into a shard-local address.
    #[inline]
    fn new(chunk: u16, unit: u16) -> Self {
        debug_assert!((unit as usize) < CHUNK_UNITS);
        Self(((chunk as u32) << CHUNK_UNIT_BITS) | (unit as u32))
    }

    /// Extracts the shard-local address from a public symbol ID.
    #[inline]
    fn from_id(id: u32) -> Self {
        Self(id & Self::LOCAL_MASK)
    }

    /// Combines this shard-local address with a shard index to form a public symbol ID.
    #[inline]
    fn into_id(self, shard: usize) -> u32 {
        debug_assert!(shard < SHARD_COUNT);
        ((shard as u32) << (32 - SHARD_BITS)) | self.0
    }

    /// Returns the index of the owning chunk in `Shard::chunks`.
    #[inline]
    fn chunk(self) -> usize {
        (self.0 >> CHUNK_UNIT_BITS) as usize
    }

    /// Returns the chunk index in the `u16` form that [`FreeSpan`] stores.
    #[inline]
    fn chunk_u16(self) -> u16 {
        (self.0 >> CHUNK_UNIT_BITS) as u16
    }

    /// Returns the 4-byte unit offset of the record within its chunk.
    #[inline]
    fn unit(self) -> usize {
        (self.0 & Self::UNIT_MASK) as usize
    }

    /// Returns the in-chunk unit offset in the `u16` form that [`FreeSpan`] stores.
    #[inline]
    fn unit_u16(self) -> u16 {
        (self.0 & Self::UNIT_MASK) as u16
    }
}

/// A non-empty free run of 4-byte units inside one allocated chunk.
///
/// Each span belongs to one chunk allocation. Two spans from different chunks never coalesce.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct FreeSpan {
    /// Index of the owning chunk in `Shard::chunks`.
    chunk: u16,

    /// Start offset within the chunk, in 4-byte units.
    unit: u16,

    /// Length of the free run, in 4-byte units. Always nonzero, and `unit + units <= CHUNK_UNITS`.
    units: u16,
}

impl FreeSpan {
    /// Creates a span of `units` 4-byte units that starts at `unit` in `chunk`.
    #[inline]
    fn new(chunk: u16, unit: u16, units: u16) -> Self {
        debug_assert!(units > 0);
        debug_assert!((unit as usize) + (units as usize) <= CHUNK_UNITS);
        Self { chunk, unit, units }
    }
}

/// The per-shard set of reclaimed record ranges and spilled chunk tails.
///
/// Spans are pairwise disjoint and maximal within each chunk. Ordering by `(chunk, unit, units)` gives `O(log F)`
/// neighbor lookup and coalescing on [`insert`](Self::insert) while keeping spans in different chunks separate.
/// [`take`](Self::take) scans linearly in `O(F)` time so the set avoids a second index and keeps memory flat.
///
/// [`insert`](Self::insert) keeps spans maximal, and [`take`](Self::take) trims only from a span's start. Any split
/// remainder keeps its original right edge and has no adjacent free neighbor.
#[derive(Default)]
struct FreeSpans {
    spans: BTreeSet<FreeSpan>,
}

impl FreeSpans {
    /// Inserts a free span and merges it with any adjacent free spans in the same chunk.
    fn insert(&mut self, mut span: FreeSpan) {
        debug_assert!(
            !self
                .spans
                .iter()
                .any(|s| s.chunk == span.chunk && s.unit < span.unit + span.units && span.unit < s.unit + s.units),
            "overlapping free span"
        );
        if let Some(&prev) = self.spans.range(..span).next_back() {
            if prev.chunk == span.chunk && prev.unit + prev.units == span.unit {
                self.spans.remove(&prev);
                span.unit = prev.unit;
                span.units += prev.units;
            }
        }
        if let Some(&next) = self.spans.range(span..).next() {
            if span.chunk == next.chunk && span.unit + span.units == next.unit {
                self.spans.remove(&next);
                span.units += next.units;
            }
        }
        self.spans.insert(span);
    }

    /// Takes the lowest-addressed free span that holds at least `units` and returns any excess to the set.
    ///
    /// This scan is linear in the number of free spans, so heavy fragmentation slows admission.
    fn take(&mut self, units: u16) -> Option<Addr> {
        debug_assert!(units > 0);
        let &found = self.spans.iter().find(|span| span.units >= units)?;
        self.spans.remove(&found);
        if found.units > units {
            // `found` is maximal and trimmed from its start, so the remainder has no adjacent free neighbors.
            self.spans
                .insert(FreeSpan::new(found.chunk, found.unit + units, found.units - units));
        }
        Some(Addr::new(found.chunk, found.unit))
    }

    /// Removes and returns the free span in `chunk` that ends at `end_unit` if it holds at least `min_units`.
    fn take_ending_at(&mut self, chunk: u16, end_unit: u16, min_units: u16) -> Option<FreeSpan> {
        debug_assert!(min_units > 0);
        // Disjoint nonzero spans ending at `end_unit` start strictly before `end_unit`, so any match is the immediate
        // predecessor of `(chunk, end_unit, 0)`.
        let probe = FreeSpan {
            chunk,
            unit: end_unit,
            units: 0,
        };
        let &prev = self.spans.range(..probe).next_back()?;
        if prev.chunk == chunk && prev.unit + prev.units == end_unit && prev.units >= min_units {
            self.spans.remove(&prev);
            Some(prev)
        } else {
            None
        }
    }
}

/// The state of bump allocation within a shard.
///
/// Every chunk before the cursor has backing storage. Only [`Active`](Self::Active) points to an allocated chunk with
/// a spillable tail. [`Unallocated`](Self::Unallocated) still holds a null pointer in `Shard::chunks`, so its space
/// never enters [`FreeSpans`].
///
/// `chunk` uses `u32` so `chunk + 1` can equal `chunks.len()` (up to 65,536) without wrapping in release builds.
/// [`Addr`] packs a 16-bit chunk into 4 bytes, and [`FreeSpan`] stores a `u16` chunk in 6 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BumpCursor {
    /// `chunks[chunk]` is null and waits for its first allocation. Invariant: `(chunk as usize) < chunks.len()`.
    Unallocated { chunk: u32 },

    /// `chunks[chunk]` is allocated, with `0 < unit < chunk_units(chunk)` so at least one unit remains.
    Active { chunk: u32, unit: u16 },

    /// No bump space remains in this shard.
    Exhausted,
}

/// One of the 16 independent partitions of a table.
///
/// A shard owns its record storage, its index, and its free set. The chunk pointers and the `resident` filter are
/// atomics, so readers use them without the lock.
struct Shard {
    /// The pointers to the record chunks of this shard, or null for chunks that the shard has not allocated yet.
    ///
    /// Chunk `i` holds `chunk_units(i)` 4-byte units. Chunks never move or deallocate while the table is live. Records
    /// inside a chunk have independent lifetimes.
    chunks: Box<[AtomicPtr<UnsafeCell<u32>>]>,

    /// The maximum number of record bytes in this shard. Always a multiple of `RECORD_ALIGN`.
    capacity: usize,

    /// A bloom filter of the strings that are resident in this shard.
    ///
    /// Each string sets one or two bits in one word. A first sighting with a clear bit skips the shard lock. False
    /// positives take a read lock but cannot admit a first sighting. Removals do not clear bits, so `refresh_filter`
    /// rebuilds the filter after enough removals. The filter uses 512 bytes.
    resident: [AtomicU64; FILTER_WORDS],

    /// The mutable state of this shard.
    ///
    /// Lookups take the read lock. Admission and the last release of a record take the write lock.
    state: RwLock<ShardState>,
}

/// The lock-protected state of a shard.
struct ShardState {
    /// The index of live records, keyed by the rotated string hash, with the shard-local address as the value.
    entries: HashTable<Addr>,

    /// The free spans of released records and of spilled chunk tails.
    free: FreeSpans,

    /// Where the next bump allocation comes from when `free` has no span large enough.
    bump: BumpCursor,

    /// The number of bytes in live records, including headers and padding.
    used: usize,

    /// The number of removals since the last rebuild of the `resident` filter.
    removed_since_refresh: usize,
}

impl Shard {
    /// Creates an empty shard with `capacity` record bytes and no allocated chunks.
    fn new(capacity: usize) -> Self {
        debug_assert!(capacity.is_multiple_of(RECORD_ALIGN));
        debug_assert!(capacity <= LAYOUT.max_shard_bytes);
        let chunk_count = capacity.div_ceil(CHUNK_BYTES);
        let bump = if chunk_count == 0 {
            BumpCursor::Exhausted
        } else {
            BumpCursor::Unallocated { chunk: 0 }
        };
        Self {
            chunks: (0..chunk_count).map(|_| AtomicPtr::new(ptr::null_mut())).collect(),
            capacity,
            resident: [const { AtomicU64::new(0) }; FILTER_WORDS],
            state: RwLock::new(ShardState {
                entries: HashTable::new(),
                free: FreeSpans::default(),
                bump,
                used: 0,
                removed_since_refresh: 0,
            }),
        }
    }

    /// Returns the usable length of chunk `index`, in 4-byte units.
    ///
    /// Every chunk has `CHUNK_UNITS` units, except that the last chunk ends at the shard capacity.
    #[inline]
    fn chunk_units(&self, index: usize) -> u16 {
        ((self.capacity - index * CHUNK_BYTES).min(CHUNK_BYTES) / RECORD_ALIGN) as u16
    }

    /// Converts a shard-local address into a pointer to its record.
    ///
    /// The `Acquire` load pairs with the `Release` store in `allocate_chunk`, so a reader sees the chunk allocation.
    ///
    /// # Safety
    ///
    /// `addr` must name an allocated unit within this shard.
    #[inline]
    unsafe fn record(&self, addr: Addr) -> *mut Record {
        let chunk = self.chunks[addr.chunk()].load(Ordering::Acquire);
        debug_assert!(!chunk.is_null());
        // SAFETY: The caller guarantees `addr` refers to an allocated unit in this chunk.
        unsafe { chunk.add(addr.unit()).cast() }
    }

    /// Increments the reference count of a live record in this shard.
    ///
    /// # Safety
    ///
    /// `addr` must name a live record in this shard for the duration of the call.
    #[inline]
    unsafe fn retain(&self, addr: Addr) {
        // SAFETY: The caller guarantees `addr` points to a live, initialized record header.
        let prev = unsafe { (*self.record(addr)).refs.fetch_add(1, Ordering::Relaxed) };
        if prev >= i32::MAX as u32 {
            std::process::abort();
        }
    }

    /// Computes the next bump cursor state after advancing `chunk` to `next_unit`.
    fn advance_bump(&self, chunk: u32, next_unit: u16) -> BumpCursor {
        if next_unit < self.chunk_units(chunk as usize) {
            BumpCursor::Active { chunk, unit: next_unit }
        } else if (chunk as usize) + 1 < self.chunks.len() {
            BumpCursor::Unallocated { chunk: chunk + 1 }
        } else {
            BumpCursor::Exhausted
        }
    }

    /// Allocates an unallocated chunk, reserves its first `units`, and advances the bump cursor.
    fn allocate_chunk(&self, state: &mut ShardState, chunk: u32, units: u16) -> Addr {
        let chunk_index = chunk as usize;
        let chunk_units = self.chunk_units(chunk_index);
        debug_assert!(chunk_index < (1 << CHUNK_INDEX_BITS));
        debug_assert!(units > 0 && units <= chunk_units);
        debug_assert!(self.chunks[chunk_index].load(Ordering::Relaxed).is_null());

        let storage: Box<[UnsafeCell<u32>]> = (0..chunk_units as usize).map(|_| UnsafeCell::new(0)).collect();
        // The `Release` store pairs with the `Acquire` load in `record`.
        self.chunks[chunk_index].store(Box::into_raw(storage).cast::<UnsafeCell<u32>>(), Ordering::Release);
        state.bump = self.advance_bump(chunk, units);
        Addr::new(chunk as u16, 0)
    }

    /// Reserves `units` 4-byte units for a new record and returns its shard-local address.
    ///
    /// First, this method searches `state.free` for a span large enough and returns any excess to `state.free`.
    /// Otherwise, it bump-allocates from `state.bump`.
    ///
    /// A record never crosses a chunk boundary. When the active tail is too small, this method first checks for a free
    /// span immediately before the active tail that combines with it to hold `units`. If none exists and the next
    /// chunk can hold `units`, the tail moves to `state.free` and allocation starts at the next chunk. If the next
    /// chunk is missing or too small, this method returns `None` and leaves the cursor unchanged. Smaller future
    /// strings can still use the remaining space.
    ///
    /// The caller must hold the shard write lock, which `state` proves.
    fn reserve(&self, state: &mut ShardState, units: u16) -> Option<Addr> {
        debug_assert!(units > 0);
        if let Some(addr) = state.free.take(units) {
            return Some(addr);
        }

        match state.bump {
            BumpCursor::Active { chunk, unit } => {
                let remaining = self.chunk_units(chunk as usize) - unit;
                if units <= remaining {
                    state.bump = self.advance_bump(chunk, unit + units);
                    return Some(Addr::new(chunk as u16, unit));
                }
                // Reuse a released span immediately before the active tail when they fit `units` together.
                if let Some(prev) = state.free.take_ending_at(chunk as u16, unit, units - remaining) {
                    state.bump = self.advance_bump(chunk, prev.unit + units);
                    return Some(Addr::new(chunk as u16, prev.unit));
                }
                // Check first. Spilling and then failing would place the tail in `state.free` while `Active` still
                // points at it.
                let next_chunk = chunk + 1;
                if (next_chunk as usize) >= self.chunks.len() || units > self.chunk_units(next_chunk as usize) {
                    return None;
                }
                // `Active` guarantees `chunks[chunk]` is already allocated and `remaining > 0`.
                state.free.insert(FreeSpan::new(chunk as u16, unit, remaining));
                Some(self.allocate_chunk(state, next_chunk, units))
            }
            BumpCursor::Unallocated { chunk } if units <= self.chunk_units(chunk as usize) => {
                Some(self.allocate_chunk(state, chunk, units))
            }
            BumpCursor::Unallocated { .. } | BumpCursor::Exhausted => None,
        }
    }

    /// Returns the `resident` word index and the bit mask for a string hash.
    ///
    /// Hash bits 32 to 37 select the word. Hash bits 0 to 5 and 16 to 21 select one or two bits in that word.
    fn filter_location(hash: u64) -> (usize, u64) {
        let index = ((hash >> 32) as usize) & (FILTER_WORDS - 1);
        let bits = (1 << (hash & 63)) | (1 << ((hash >> 16) & 63));
        (index, bits)
    }

    /// Counts one removal, and rebuilds the `resident` filter from the index when enough removals add up.
    ///
    /// A rebuild clears the bits of removed strings. The caller must hold the shard write lock, which `state` proves.
    fn refresh_filter(&self, state: &mut ShardState, hasher: &RandomState) {
        state.removed_since_refresh += 1;
        if state.removed_since_refresh < (state.entries.len() / 2).max(MIN_FILTER_REFRESH_REMOVALS) {
            return;
        }
        // Store each word once after building all words, so no live entry loses its bits.
        let mut words = [0; FILTER_WORDS];
        for &addr in &state.entries {
            // SAFETY: The shard write lock keeps indexed records live and allocated.
            let text = unsafe { Record::value(self.record(addr)) };
            let (index, bits) = Self::filter_location(hasher.hash_one(text));
            words[index] |= bits;
        }
        for (slot, word) in self.resident.iter().zip(words) {
            slot.store(word, Ordering::Release);
        }
        state.removed_since_refresh = 0;
    }
}

impl Drop for Shard {
    /// Frees every allocated chunk.
    ///
    /// This is the only place where chunk memory returns to the allocator.
    fn drop(&mut self) {
        for (index, slot) in self.chunks.iter().enumerate() {
            let chunk = slot.load(Ordering::Relaxed);
            if !chunk.is_null() {
                // SAFETY: This is the original allocation from `allocate_chunk` with matching length, and `&mut self`
                // ensures no reader remains.
                unsafe {
                    drop(Box::from_raw(ptr::slice_from_raw_parts_mut(
                        chunk,
                        self.chunk_units(index) as usize,
                    )))
                };
            }
        }
    }
}

/// A bounded string dictionary with two-hit admission and lock-free ID reads.
///
/// IDs stay stable while a reference is live. Their storage is available for reuse when the last reference drops.
/// Admission requires a second sighting in the same thread before another string overwrites the witness slot. Strings
/// longer than 256 bytes stay out of the dictionary.
///
/// # Design
///
/// `SymbolTable` serves packed contexts, which pack a metric name and its tags into one allocation with 4-byte handles.
/// [`GenericMapInterner`](super::GenericMapInterner) serves callers that need a self-contained handle and admission on
/// the first lookup. The two types have different contracts, so they stay separate.
///
/// ## Shards, chunks, and IDs
///
/// The table has 16 shards. Each shard owns its lock, index, free set, bump cursor, and record storage. An ID holds
/// three fields. The shard index uses the top 4 bits, the chunk index the next 16 bits, and the 4-byte unit offset the
/// low 12 bits:
///
/// ```text
/// 31      28 27            12 11         0
/// ┏━━━━━━━━━┯━━━━━━━━━━━━━━━━┯━━━━━━━━━━━┓
/// ┃  shard  │  chunk index   │ unit off  ┃
/// ┃ (4 bits)│   (16 bits)    │ (12 bits) ┃
/// ┗━━━━━━━━━┷━━━━━━━━━━━━━━━━┷━━━━━━━━━━━┛
/// ```
///
/// Each shard allocates storage on demand in 16 KiB chunks (`4,096` 4-byte units). Each chunk is an independent heap
/// allocation that never moves or frees while the table is live. A shard addresses up to 65,536 chunks (1 GiB), so
/// [`SymbolTable::new`] clamps total capacity to 16 GiB across 16 shards.
///
/// Each shard fills its chunks in order through a bump cursor with three states. `Unallocated` names the next chunk
/// whose storage is still null. `Active` names the chunk being filled, whose unused end is its tail. `Exhausted` means
/// no bump space remains.
///
/// A record never crosses a chunk boundary. If the next chunk can hold a record that does not fit in the active tail,
/// the tail moves to the shard's free set. Smaller future strings can then reuse the tail. Released records return to
/// the same free set and coalesce only with adjacent free spans in the same chunk.
///
/// ## Hash bits
///
/// One 64-bit hash of each string drives every lookup:
///
/// - Bits 60 to 63 select the shard.
/// - Bits 0 to 12 select the thread-local witness slot.
/// - Bits 32 to 37 select the word in the shard's `resident` bloom filter, and bits 0 to 5 and 16 to 21 select its
///   one or two bits.
/// - The shard's hash table rotates the hash left by 28 bits, moving shard bits 60 to 63 into bits 24 to 27. The top
///   seven control-tag bits then read original bits 29 to 35. Both the bucket index and control tags stay free of
///   constant shard bits below 2^24 buckets per shard.
///
/// ## Lock-free reads
///
/// An owner of an ID reads its string with the unsafe [`SymbolTable::get_unchecked`], which takes no lock. The record
/// cannot move or change while a reference is live, and its chunk stays allocated until the table drops.
///
/// ## Two-hit admission
///
/// A string enters the table only on its second sighting in the same thread. Each thread keeps a witness table of
/// 8,192 8-byte fingerprints (64 KiB), allocated on first use and freed on thread exit. The first sighting records a
/// fingerprint in its witness slot and returns `None`. This keeps one-off strings, such as unique IDs in tags, from
/// filling the table.
///
/// The trade-off is that callers must store the first sighting of a recurring string inline. A string that alternates
/// between threads, or collides in a witness slot, can need extra sightings. A first sighting checks the shard's
/// 512-byte `resident` bloom filter and the witness without a lock. A possible filter match takes the shard read lock.
///
/// ## Memory
///
/// Released records return their space to the shard's free set for reuse. Chunks never return to the allocator until
/// the table drops, so the table keeps its peak chunk usage.
///
/// ## Thread safety
///
/// `SymbolTable` is `Send` and `Sync` through its fields. The shard locks guard all index, cursor, and free-set
/// changes. Record headers use atomic reference counts, and chunk pointers are atomics.
pub struct SymbolTable {
    /// The unique ID of this table in witness slots.
    table_id: usize,

    /// The hasher for all strings in this table.
    hasher: RandomState,

    /// The shards of this table.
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
            table_id: NEXT_TABLE.fetch_add(1, Ordering::Relaxed),
            hasher: RandomState::default(),
            shards: std::array::from_fn(|i| {
                Shard::new((units / SHARD_COUNT + usize::from(i < units % SHARD_COUNT)) * RECORD_ALIGN)
            }),
        }
    }

    /// Returns the number of active symbols.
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

    /// Returns `true` if the dictionary has no active symbols.
    ///
    /// # Panics
    ///
    /// Panics if a shard lock is poisoned.
    pub fn is_empty(&self) -> bool {
        self.shards
            .iter()
            .all(|shard| shard.state.read().unwrap().entries.is_empty())
    }

    /// Returns the number of bytes occupied by active records, including their headers and padding.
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

    /// Splits an ID into its shard and the shard-local address of its record.
    #[inline]
    fn split_id(&self, id: u32) -> (&Shard, Addr) {
        let shard = &self.shards[(id >> (32 - SHARD_BITS)) as usize];
        (shard, Addr::from_id(id))
    }

    /// Returns the existing symbol, or admits a repeat if there is space.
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
    /// 2. If the count is 1, the method takes the shard write lock. A concurrent `try_intern` can still raise the
    ///    count while this thread waits, because lookups retain under the read lock.
    /// 3. Under the lock, an `AcqRel` decrement runs. If the old count is not 1, another reference arrived or left
    ///    during the wait, and the method returns.
    /// 4. If the count reaches zero, this thread frees the record. It removes the record from the index, subtracts its
    ///    size from `used`, and puts its span in the free set.
    /// 5. The removal counts toward the next rebuild of the `resident` filter.
    ///
    /// A lookup or admission finds and retains records only under the shard lock. So a lookup cannot retain a record
    /// after its count reaches zero. A freed span returns to the free set and never to the allocator. Later admissions
    /// can overwrite it.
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

/// An owned reference to an interned symbol, tied to the lifetime of its table.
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

    /// Transfers this reference to an ID.
    ///
    /// The symbol does not release its reference, so the caller owns one reference to the ID. Call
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

#[cfg(test)]
mod tests {
    use std::{sync::Barrier, thread};

    use super::*;

    #[test]
    fn singletons_leave_space_for_late_shared_symbols() {
        let table = SymbolTable::new(8 * 1024 * 1024);
        let count = if cfg!(miri) { 256 } else { 200_000 };
        for n in 0..count {
            let value = format!("correlation_id:12345678-1234-1234-1234-{n:012x}");
            assert_eq!(value.len(), 51);
            assert!(table.try_intern(&value).is_none());
        }
        assert_eq!(table.len_bytes(), 0);
        assert!(table
            .shards
            .iter()
            .all(|shard| shard.chunks.iter().all(|slot| slot.load(Ordering::Relaxed).is_null())));

        let shared = "deployment:service-shared-across-context";
        assert_eq!(shared.len(), 40);
        assert!(table.try_intern(shared).is_none());
        let a = table.try_intern(shared).unwrap();
        let b = table.try_intern(shared).unwrap();
        assert_eq!(a.id(), b.id());
        assert_eq!(&*b, shared);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn concurrent_id_reads_do_not_take_the_shard_lock() {
        let value = "deployment:read-while-the-writer-holds-the-shard";
        let table = SymbolTable::new(64 * 1024);
        assert!(table.try_intern(value).is_none());
        let symbol = table.try_intern(value).unwrap();
        let (shard, _) = table.split_id(symbol.id());
        let _writer = shard.state.write().unwrap();
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let reads = if cfg!(miri) { 64 } else { 10_000 };
                    for _ in 0..reads {
                        assert_eq!(&*symbol, value);
                    }
                });
            }
        });
    }

    #[test]
    fn churn_clears_stale_bits_without_hiding_live_symbols() {
        let table = SymbolTable::new(64 * 1024);
        let value = "deployment:highly-reused";
        assert!(table.try_intern(value).is_none());
        let live = table.try_intern(value).unwrap();
        let shard_id = live.id() >> (32 - SHARD_BITS);

        let churn = (0..).map(|n| format!("deployment:one-live-at-a-time:{n}"));
        for text in churn
            .filter(|value| (table.hasher.hash_one(value.as_str()) >> (64 - SHARD_BITS)) as u32 == shard_id)
            .take(2 * MIN_FILTER_REFRESH_REMOVALS)
        {
            assert!(table.try_intern(&text).is_none());
            drop(table.try_intern(&text).unwrap());
        }

        let (shard, _) = table.split_id(live.id());
        let occupied: u32 = shard
            .resident
            .iter()
            .map(|word| word.load(Ordering::Relaxed).count_ones())
            .sum();
        assert!((1..=2).contains(&occupied));
        thread::scope(|scope| {
            scope
                .spawn(|| assert_eq!(table.try_intern(value).unwrap().id(), live.id()))
                .join()
                .unwrap();
        });
    }

    #[test]
    fn final_reference_reclaims_the_exact_record() {
        let value = "deployment:";
        let table = SymbolTable::new(2048);
        assert!(table.try_intern(value).is_none());
        let a = table.try_intern(value).unwrap();
        let id = a.id();
        let b = a.clone();
        let bytes = table.len_bytes();
        drop(a);
        assert_eq!(table.len_bytes(), bytes);
        assert_eq!(&*b, value);
        drop(b);
        assert!(table.is_empty());
        assert_eq!(table.len_bytes(), 0);
        let next = table.try_intern(value).unwrap();
        assert_eq!(next.id(), id);
        assert_eq!(table.len_bytes(), bytes);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn concurrent_intern_and_final_drop_reclaim_the_record() {
        let value = "deployment:shared-during-churn";
        let table = SymbolTable::new(64 * 1024);
        let start = Barrier::new(4);
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    start.wait();
                    for _ in 0..10_000 {
                        let symbol = table.try_intern(value).or_else(|| table.try_intern(value)).unwrap();
                        assert_eq!(&*symbol, value);
                    }
                });
            }
        });
        assert_eq!(table.len(), 0);
        assert_eq!(table.len_bytes(), 0);
    }

    #[test]
    fn reserve_reuses_and_splits_chunk_tail_before_reporting_full() {
        let shard = Shard::new(CHUNK_BYTES + 32);
        let mut state = shard.state.write().unwrap();
        let tail_unit = (CHUNK_UNITS - 4) as u16;

        assert_eq!(shard.reserve(&mut state, tail_unit), Some(Addr::new(0, 0)));
        assert_eq!(shard.reserve(&mut state, 8), Some(Addr::new(1, 0)));
        assert_eq!(shard.reserve(&mut state, 2), Some(Addr::new(0, tail_unit)));
        assert_eq!(shard.reserve(&mut state, 2), Some(Addr::new(0, tail_unit + 2)));
        assert_eq!(shard.reserve(&mut state, 2), None);
    }

    #[test]
    fn free_spans_coalesce_within_chunk_but_never_across_chunks() {
        let mut free = FreeSpans::default();
        let tail_unit = (CHUNK_UNITS - 4) as u16;

        // Left-only, right-only, and three-way merges within chunk 0.
        free.insert(FreeSpan::new(0, 0, 4));
        free.insert(FreeSpan::new(0, 4, 4));
        assert_eq!(free.spans.len(), 1);
        free.insert(FreeSpan::new(0, 12, 4));
        free.insert(FreeSpan::new(0, 8, 4));
        assert_eq!(free.spans.len(), 1);
        assert_eq!(free.take(16), Some(Addr::new(0, 0)));
        assert!(free.spans.is_empty());

        // Adjacent spans at the end of chunk 0 and start of chunk 1 stay separate in both insertion orders.
        free.insert(FreeSpan::new(0, tail_unit, 4));
        free.insert(FreeSpan::new(1, 0, 8));
        assert_eq!(free.spans.len(), 2);
        assert_eq!(free.take(10), None);
        assert_eq!(free.take(4), Some(Addr::new(0, tail_unit)));
        assert_eq!(free.take(8), Some(Addr::new(1, 0)));
        assert!(free.spans.is_empty());

        free.insert(FreeSpan::new(1, 0, 8));
        free.insert(FreeSpan::new(0, tail_unit, 4));
        assert_eq!(free.spans.len(), 2);
        assert_eq!(free.take(10), None);

        // A span before chunk 0's tail coalesces with it, still without crossing into chunk 1.
        free.insert(FreeSpan::new(0, tail_unit - 4, 4));
        assert_eq!(free.spans.len(), 2);
        assert_eq!(free.take(8), Some(Addr::new(0, tail_unit - 4)));
        assert_eq!(free.take(8), Some(Addr::new(1, 0)));
        assert!(free.spans.is_empty());
    }

    #[test]
    fn oversized_request_preserves_unallocated_partial_chunk_and_active_tail() {
        let shard = Shard::new(CHUNK_BYTES + 16);
        let mut state = shard.state.write().unwrap();
        let tail_unit = (CHUNK_UNITS - 4) as u16;

        assert_eq!(shard.reserve(&mut state, tail_unit), Some(Addr::new(0, 0)));
        // Chunk 0 has 4 units left and chunk 1 holds only 4 units, so an 8-unit request fails without spilling or
        // allocating chunk 1.
        assert_eq!(shard.reserve(&mut state, 8), None);
        assert!(shard.chunks[1].load(Ordering::Relaxed).is_null());
        assert!(state.free.spans.is_empty());

        // A 4-unit request fills chunk 0 exactly and leaves chunk 1 unallocated.
        assert_eq!(shard.reserve(&mut state, 4), Some(Addr::new(0, tail_unit)));
        assert_eq!(state.bump, BumpCursor::Unallocated { chunk: 1 });
        assert!(shard.chunks[1].load(Ordering::Relaxed).is_null());

        // An oversized request against unallocated chunk 1 fails without allocating or exhausting it.
        assert_eq!(shard.reserve(&mut state, 8), None);
        assert_eq!(state.bump, BumpCursor::Unallocated { chunk: 1 });
        assert!(shard.chunks[1].load(Ordering::Relaxed).is_null());

        // A fitting request allocates chunk 1 and exhausts the shard.
        assert_eq!(shard.reserve(&mut state, 4), Some(Addr::new(1, 0)));
        assert_eq!(state.bump, BumpCursor::Exhausted);
        assert_eq!(shard.reserve(&mut state, 2), None);
    }

    #[test]
    fn zero_and_tiny_capacities_round_and_refuse_interns_without_allocating() {
        let empty = SymbolTable::new(0);
        assert_eq!(empty.capacity_bytes(), 0);
        assert!(empty.try_intern("env:prod").is_none());
        assert!(empty.try_intern("env:prod").is_none());
        assert!(empty.is_empty());
        assert_eq!(empty.len_bytes(), 0);

        assert_eq!(SymbolTable::new(7).capacity_bytes(), 4);
        let tiny = SymbolTable::new(67);
        assert!(tiny.try_intern("").is_none());
        assert!(tiny.try_intern("").is_none());
        assert!(tiny.is_empty());
    }

    #[test]
    fn empty_and_max_length_symbols_respect_bounds() {
        let table = SymbolTable::new(64 * 1024);
        assert!(table.try_intern("").is_none());
        let empty = table.try_intern("").unwrap();
        assert_eq!(&*empty, "");
        assert_eq!(table.len_bytes(), HEADER_BYTES);

        let max = "a".repeat(MAX_SYMBOL_BYTES);
        assert!(table.try_intern(&max).is_none());
        let admitted = table.try_intern(&max).unwrap();
        assert_eq!(&*admitted, max);

        let over = "b".repeat(MAX_SYMBOL_BYTES + 1);
        assert!(table.try_intern(&over).is_none());
        assert!(table.try_intern(&over).is_none());
    }

    #[test]
    fn addr_round_trips_extreme_id_bounds() {
        let min = Addr::new(0, 0);
        assert_eq!(min.into_id(0), 0);
        assert_eq!(Addr::from_id(0), min);

        let max = Addr::new(u16::MAX, (CHUNK_UNITS - 1) as u16);
        let max_id = max.into_id(SHARD_COUNT - 1);
        assert_eq!(max_id, u32::MAX);
        assert_eq!(Addr::from_id(max_id), max);
        assert_eq!(max.chunk(), u16::MAX as usize);
        assert_eq!(max.unit(), CHUNK_UNITS - 1);
    }

    #[test]
    fn released_record_coalesces_with_spilled_chunk_tail() {
        // Each shard gets `CHUNK_BYTES + 64` bytes so a record can spill chunk 0's tail into chunk 1, and dropping the
        // preceding record must coalesce with that spilled tail to fit a larger combined record.
        let shard_cap = CHUNK_BYTES + 64;
        let table = SymbolTable::new(shard_cap * SHARD_COUNT);
        let target_shard = 0u64;
        let mut names = (0..)
            .map(|n| format!("k{n:04}:{}", "x".repeat(25)))
            .filter(|s| table.hasher.hash_one(s.as_str()) >> (64 - SHARD_BITS) == target_shard);

        // Fill chunk 0 with 40-byte (10-unit) records: 409 * 40 = 16,360 bytes, leaving a 24-byte (6-unit) tail.
        let mut held = Vec::new();
        for _ in 0..(CHUNK_BYTES / 40) {
            let s = names.next().unwrap();
            assert_eq!(Record::allocation_size(s.len()), 40);
            assert!(table.try_intern(&s).is_none());
            held.push(table.try_intern(&s).unwrap());
        }
        // Next 40-byte record cannot fit in the 24-byte tail, so it spills the tail to `free` and allocates chunk 1.
        let spill = names.next().unwrap();
        assert!(table.try_intern(&spill).is_none());
        let _spill_sym = table.try_intern(&spill).unwrap();

        // Drop the last record in chunk 0 (40 B) so it merges with the 24 B tail into a 64 B span.
        let last_in_chunk0 = held.pop().unwrap();
        let expected_id = last_in_chunk0.id();
        drop(last_in_chunk0);

        // A 64-byte record (56-byte string) must land directly at the merged chunk 0 span.
        let merged = (0..)
            .map(|n| format!("m{n:04}:{}", "y".repeat(50)))
            .find(|s| table.hasher.hash_one(s.as_str()) >> (64 - SHARD_BITS) == target_shard)
            .unwrap();
        assert_eq!(Record::allocation_size(merged.len()), 64);
        assert!(table.try_intern(&merged).is_none());
        let merged_sym = table.try_intern(&merged).unwrap();
        assert_eq!(merged_sym.id(), expected_id);
        assert_eq!(&*merged_sym, merged);
    }

    #[test]
    fn table_layout_derives_consistent_values_from_params() {
        assert_eq!(LAYOUT.shard_bits, 4);
        assert_eq!(LAYOUT.chunk_unit_bits, 12);
        assert_eq!(LAYOUT.chunk_index_bits, 16);
        assert_eq!(LAYOUT.max_shard_bytes, 1024 * 1024 * 1024);
        assert_eq!(LAYOUT.max_table_units, (16u64 * 1024 * 1024 * 1024) / 4);
        assert_eq!(LAYOUT.witness_count, 8192);
        assert_eq!(LAYOUT.filter_words, 64);
        assert_eq!(LAYOUT.table_hash_rotate, 28);

        let alt = TableLayout::derive(TableParams {
            shards: 32,
            chunk_bytes: 8 * 1024,
            max_symbol_bytes: 128,
            witness_bytes_per_thread: 32 * 1024,
            filter_bytes_per_shard: 1024,
            min_filter_refresh_removals: 32,
        });
        assert_eq!(alt.shard_bits, 5);
        assert_eq!(alt.chunk_unit_bits, 11);
        assert_eq!(alt.chunk_index_bits, 16);
        assert_eq!(alt.max_shard_bytes, 512 * 1024 * 1024);
        assert_eq!(alt.witness_count, 4096);
        assert_eq!(alt.filter_words, 128);
        assert_eq!(alt.table_hash_rotate, 29);
    }

    #[test]
    fn reclaimed_space_before_active_tail_coalesces_for_larger_symbol() {
        // Regression test: dropping a small record in an otherwise empty 128-byte shard splits it into a 12-byte free
        // span and a 116-byte active tail. A subsequent 112-byte string (120-byte record) must combine both and admit.
        let table = SymbolTable::new(2048);
        let small = "a";
        let target_shard = table.hasher.hash_one(small) >> (64 - SHARD_BITS);
        assert!(table.try_intern(small).is_none());
        let live_small = table.try_intern(small).unwrap();
        drop(live_small);
        assert!(table.is_empty());

        let large = (0..)
            .map(|n| format!("l{n:04}:{}", "z".repeat(106)))
            .find(|s| table.hasher.hash_one(s.as_str()) >> (64 - SHARD_BITS) == target_shard)
            .unwrap();
        assert_eq!(large.len(), 112);
        assert_eq!(Record::allocation_size(large.len()), 120);
        assert!(table.try_intern(&large).is_none());
        let live_large = table.try_intern(&large).unwrap();
        assert_eq!(&*live_large, large);
        assert_eq!(table.len(), 1);
        assert_eq!(table.len_bytes(), 120);
    }

    #[test]
    fn full_shard_refuses_a_repeat_sighting() {
        let value = "tag:one";
        let size = Record::allocation_size(value.len());
        let table = SymbolTable::new(size * SHARD_COUNT);
        let shard = table.hasher.hash_one(value) >> (64 - SHARD_BITS);
        let other = (0..=0xfff)
            .map(|n| format!("tag:{n:03x}"))
            .find(|text| table.hasher.hash_one(text.as_str()) >> (64 - SHARD_BITS) == shard)
            .unwrap();

        assert!(table.try_intern(value).is_none());
        let live = table.try_intern(value).unwrap();
        assert!(table.try_intern(&other).is_none());
        assert!(table.try_intern(&other).is_none());
        assert_eq!(table.len(), 1);
        assert_eq!(table.len_bytes(), size);
        drop(live);
        assert_eq!(&*table.try_intern(&other).unwrap(), other);
    }
}
