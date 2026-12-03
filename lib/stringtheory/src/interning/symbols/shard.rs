//! One independent shard of a symbol table.
//!
//! This module depends on `storage`. A [`Shard`] owns its chunk pointers, its inline `resident` bloom
//! filter, and its lock-protected [`ShardState`] (hash index, [`FreeSpans`], and [`BumpCursor`]). Readers load chunk
//! pointers and check the bloom filter atomically without taking the shard lock.

use std::{
    cell::UnsafeCell,
    hash::BuildHasher,
    process, ptr,
    sync::{
        atomic::{AtomicPtr, AtomicU64, Ordering},
        RwLock,
    },
};

use foldhash::fast::RandomState;
use hashbrown::HashTable;

use super::{
    storage::{Addr, BumpCursor, FreeSpan, FreeSpans, Record},
    CHUNK_BYTES, CHUNK_INDEX_BITS, FILTER_WORDS, MAX_SHARD_BYTES, MIN_FILTER_REFRESH_REMOVALS, RECORD_ALIGN,
};

/// One independent partition of a symbol table.
///
/// A shard owns its record storage, its hash index, and its free set. The chunk pointers and `resident` bloom filter
/// are atomics, so readers use them without taking the lock.
pub(super) struct Shard {
    /// Pointers to the record chunks of this shard, or null for chunks not yet allocated.
    ///
    /// Chunk `i` holds `chunk_units(i)` 4-byte units. Chunks never move or deallocate while the table is live. Records
    /// inside a chunk have independent lifetimes.
    chunks: Box<[AtomicPtr<UnsafeCell<u32>>]>,

    /// Maximum number of record bytes in this shard. Always a multiple of [`RECORD_ALIGN`].
    pub(super) capacity: usize,

    /// Inline bloom filter of the strings live in this shard.
    ///
    /// Each string sets one or two bits in one word. A first sighting with a clear bit skips the shard lock. False
    /// positives take a read lock but cannot admit a first sighting. Removals do not clear bits, so
    /// [`refresh_filter`](Self::refresh_filter) rebuilds the filter after enough removals.
    pub(super) resident: [AtomicU64; FILTER_WORDS],

    /// Lock-protected index and allocator state of this shard.
    ///
    /// Lookups take the read lock. Admission and the final release of a record take the write lock.
    pub(super) state: RwLock<ShardState>,
}

/// The lock-protected state of a [`Shard`].
pub(super) struct ShardState {
    /// Hash index of live records, keyed by the rotated string hash, storing each record's shard-local [`Addr`].
    pub(super) entries: HashTable<Addr>,

    /// Free spans of released records and spilled chunk tails.
    pub(super) free: FreeSpans,

    /// Bump allocation cursor used when `free` has no span large enough.
    bump: BumpCursor,

    /// Number of bytes in live records, including headers and padding.
    pub(super) used: usize,

    /// Number of removals since the last rebuild of the `resident` filter.
    removed_since_refresh: usize,
}

impl Shard {
    /// Creates an empty shard with `capacity` record bytes and no allocated chunks.
    pub(super) fn new(capacity: usize) -> Self {
        debug_assert!(capacity.is_multiple_of(RECORD_ALIGN));
        debug_assert!(capacity <= MAX_SHARD_BYTES);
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
    pub(super) fn chunk_units(&self, index: usize) -> u16 {
        ((self.capacity - index * CHUNK_BYTES).min(CHUNK_BYTES) / RECORD_ALIGN) as u16
    }

    /// Converts a shard-local [`Addr`] into a pointer to its [`Record`].
    ///
    /// The `Acquire` load pairs with the `Release` store in [`allocate_chunk`](Self::allocate_chunk), so a reader sees
    /// the chunk allocation.
    ///
    /// # Safety
    ///
    /// `addr` must name an allocated unit within this shard.
    #[inline]
    pub(super) unsafe fn record(&self, addr: Addr) -> *mut Record {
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
    pub(super) unsafe fn retain(&self, addr: Addr) {
        // SAFETY: The caller guarantees `addr` points to a live, initialized record header.
        let prev = unsafe { (*self.record(addr)).refs.fetch_add(1, Ordering::Relaxed) };
        if prev >= i32::MAX as u32 {
            process::abort();
        }
    }

    /// Computes the next [`BumpCursor`] state after advancing `chunk` to `next_unit`.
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

    /// Reserves `units` 4-byte units for a new record and returns its shard-local [`Addr`].
    ///
    /// First, this method searches `state.free` for a span large enough and returns any excess to `state.free`.
    /// Otherwise, it bump-allocates from `state.bump`.
    ///
    /// A record never crosses a chunk boundary. When the active tail is too small, this method checks for a free span
    /// right before the tail that, with the tail, holds `units`. If none exists and the next chunk can hold `units`,
    /// the tail moves to `state.free` and allocation starts at the next chunk. If the next chunk is missing or too
    /// small, this method returns `None` and leaves the cursor unchanged. Smaller future strings can still use the
    /// tail.
    ///
    /// The caller must hold the shard write lock, which `state` proves.
    pub(super) fn reserve(&self, state: &mut ShardState, units: u16) -> Option<Addr> {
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
                // Reuse a released span right before the active tail when they fit `units` together.
                if let Some(prev) = state.free.take_ending_at(chunk as u16, unit, units - remaining) {
                    state.bump = self.advance_bump(chunk, prev.unit() + units);
                    return Some(Addr::new(chunk as u16, prev.unit()));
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

    /// Returns the `resident` word index and bit mask for a string hash.
    ///
    /// Hash bits starting at bit 32 select the word (`(hash >> 32) & (FILTER_WORDS - 1)`). Hash bits 0 to 5 and 16 to
    /// 21 select one or two bits in that word.
    #[inline]
    pub(super) fn filter_location(hash: u64) -> (usize, u64) {
        let index = ((hash >> 32) as usize) & (FILTER_WORDS - 1);
        let bits = (1 << (hash & 63)) | (1 << ((hash >> 16) & 63));
        (index, bits)
    }

    /// Counts one removal and rebuilds the `resident` filter from live entries once enough removals accumulate.
    ///
    /// A shard rebuilds its filter after the larger of half its live entries and `MIN_FILTER_REFRESH_REMOVALS`
    /// removals. A rebuild clears the bits of removed strings. The caller must hold the shard write lock, which
    /// `state` proves.
    pub(super) fn refresh_filter(&self, state: &mut ShardState, hasher: &RandomState) {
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

    #[cfg(test)]
    pub(super) fn all_chunks_unallocated(&self) -> bool {
        self.chunks.iter().all(|slot| slot.load(Ordering::Relaxed).is_null())
    }

    #[cfg(test)]
    pub(super) fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    #[cfg(test)]
    pub(super) fn is_chunk_allocated(&self, index: usize) -> bool {
        !self.chunks[index].load(Ordering::Relaxed).is_null()
    }
}

#[cfg(test)]
impl ShardState {
    pub(super) fn bump(&self) -> BumpCursor {
        self.bump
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
