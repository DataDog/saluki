//! Record layout, chunk-local addressing, free spans, and bump allocation state.
//!
//! This module builds four primitives in reading order:
//!
//! 1. [`Record`] defines the bytes stored inside a chunk for one string.
//! 2. [`Addr`] packs a record's `(chunk, 4-byte unit)` coordinates into 4 bytes.
//! 3. [`FreeSpan`] and [`FreeSpans`] track freed space inside chunks and merge adjacent spans only within one chunk.
//! 4. [`BumpCursor`] models bump allocation across chunks that allocate on first use.

use std::{collections::BTreeSet, mem, slice, str, sync::atomic::AtomicU32};

use super::{CHUNK_UNITS, CHUNK_UNIT_BITS, HEADER_BYTES, RECORD_ALIGN, SHARD_BITS, SHARD_COUNT};

// Verify that concrete storage types match the layout ABI sizes and stay compact.
// `BumpCursor` stays 8 bytes, matching the size of a `usize` on 64-bit targets.
const _: () = {
    assert!(mem::align_of::<Record>() == RECORD_ALIGN);
    assert!(mem::size_of::<Record>() == HEADER_BYTES);
    assert!(mem::size_of::<Addr>() == 4);
    assert!(mem::size_of::<FreeSpan>() == 6);
    assert!(mem::size_of::<BumpCursor>() == 8);
};

/// The header of one string record in chunk storage.
///
/// The string bytes follow the header directly. Padding rounds each record up to a multiple of [`RECORD_ALIGN`], so
/// the next record starts aligned:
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
pub(super) struct Record {
    /// Number of owned references ([`Symbol`](super::Symbol) handles or unreleased raw IDs) to this record.
    ///
    /// The count reaches zero only on the final release, which then removes the record under the shard write lock.
    pub(super) refs: AtomicU32,

    /// Length of the string data, in bytes.
    pub(super) len: u32,
}

impl Record {
    /// Returns the number of bytes that a record for a string of `len` bytes uses, including header and padding.
    #[inline]
    pub(super) fn allocation_size(len: usize) -> usize {
        (HEADER_BYTES + len).next_multiple_of(RECORD_ALIGN)
    }

    /// Borrows the string data of a record.
    ///
    /// # Safety
    ///
    /// `record` must point to an initialized record with valid UTF-8 data. The record must stay live for `'a`. A
    /// caller meets this rule by holding an owned reference, or by holding the shard lock while the record stays in
    /// the index.
    #[inline]
    pub(super) unsafe fn value<'a>(record: *const Self) -> &'a str {
        // SAFETY: The caller guarantees the header and `len` trailing bytes are initialized and live. The table writes
        // only bytes from a `&str`, so the slice is valid UTF-8.
        unsafe {
            let bytes = slice::from_raw_parts(record.add(1).cast::<u8>(), (*record).len as usize);
            str::from_utf8_unchecked(bytes)
        }
    }
}

/// The shard-local address of a 4-byte-aligned [`Record`].
///
/// An `Addr` packs a chunk index in bits 12 to 27 and a 4-byte unit offset inside that chunk in bits 0 to 11. The top
/// 4 bits stay zero so [`Addr::into_id`] can OR the shifted shard index into them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub(super) struct Addr(u32);

impl Addr {
    /// Mask for the low unit-offset bits within one chunk.
    const UNIT_MASK: u32 = (1 << CHUNK_UNIT_BITS) - 1;

    /// Mask for the low shard-local address bits inside a public ID.
    const LOCAL_MASK: u32 = (1 << (32 - SHARD_BITS)) - 1;

    /// Packs a chunk index and an in-chunk unit offset into a shard-local address.
    #[inline]
    pub(super) fn new(chunk: u16, unit: u16) -> Self {
        debug_assert!((unit as usize) < CHUNK_UNITS);
        Self(((chunk as u32) << CHUNK_UNIT_BITS) | (unit as u32))
    }

    /// Extracts the shard-local address from a public symbol ID.
    #[inline]
    pub(super) fn from_id(id: u32) -> Self {
        Self(id & Self::LOCAL_MASK)
    }

    /// Combines this shard-local address with a shard index to form a public symbol ID.
    #[inline]
    pub(super) fn into_id(self, shard: usize) -> u32 {
        debug_assert!(shard < SHARD_COUNT);
        ((shard as u32) << (32 - SHARD_BITS)) | self.0
    }

    /// Returns the index of the owning chunk as a `usize`.
    #[inline]
    pub(super) fn chunk(self) -> usize {
        (self.0 >> CHUNK_UNIT_BITS) as usize
    }

    /// Returns the index of the owning chunk as a `u16`.
    #[inline]
    pub(super) fn chunk_u16(self) -> u16 {
        (self.0 >> CHUNK_UNIT_BITS) as u16
    }

    /// Returns the 4-byte unit offset of the record within its chunk as a `usize`.
    #[inline]
    pub(super) fn unit(self) -> usize {
        (self.0 & Self::UNIT_MASK) as usize
    }

    /// Returns the 4-byte unit offset of the record within its chunk as a `u16`.
    #[inline]
    pub(super) fn unit_u16(self) -> u16 {
        (self.0 & Self::UNIT_MASK) as u16
    }
}

/// A non-empty free run of 4-byte units inside one allocated chunk.
///
/// Each span carries its owning `chunk` index, so spans from different chunks never merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct FreeSpan {
    /// Index of the owning chunk.
    chunk: u16,

    /// Start offset within the chunk, in 4-byte units.
    unit: u16,

    /// Length of the free run, in 4-byte units. Always nonzero, with `unit + units <= CHUNK_UNITS`.
    units: u16,
}

impl FreeSpan {
    /// Creates a span of `units` 4-byte units starting at `unit` in `chunk`.
    #[inline]
    pub(super) fn new(chunk: u16, unit: u16, units: u16) -> Self {
        debug_assert!(units > 0);
        debug_assert!((unit as usize) + (units as usize) <= CHUNK_UNITS);
        Self { chunk, unit, units }
    }

    /// Returns the start offset of this span within its chunk, in 4-byte units.
    #[inline]
    pub(super) fn unit(self) -> u16 {
        self.unit
    }

    #[cfg(test)]
    pub(super) fn chunk(self) -> u16 {
        self.chunk
    }

    #[cfg(test)]
    pub(super) fn units(self) -> u16 {
        self.units
    }
}

/// The per-shard set of freed record spans and spilled chunk tails.
///
/// Spans are pairwise disjoint and maximal within each chunk. Ordering by `(chunk, unit, units)` gives `O(log F)`
/// neighbor lookup and merging on [`insert`](Self::insert), where `F` is the number of free spans. Because each span
/// names its chunk, spans in different chunks never merge. [`take`](Self::take) scans linearly in `O(F)` time so the
/// set needs no second index.
///
/// [`insert`](Self::insert) keeps spans maximal, and [`take`](Self::take) trims only from a span's start. Any split
/// remainder keeps its original right edge and has no adjacent free neighbor.
#[derive(Default)]
pub(super) struct FreeSpans {
    spans: BTreeSet<FreeSpan>,
}

impl FreeSpans {
    /// Inserts a free span and merges it with any adjacent free spans in the same chunk.
    pub(super) fn insert(&mut self, mut span: FreeSpan) {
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
    /// This scan is linear in `F`, the number of free spans, so heavy fragmentation slows admission.
    pub(super) fn take(&mut self, units: u16) -> Option<Addr> {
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
    pub(super) fn take_ending_at(&mut self, chunk: u16, end_unit: u16, min_units: u16) -> Option<FreeSpan> {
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

    #[cfg(test)]
    pub(super) fn iter(&self) -> impl Iterator<Item = FreeSpan> + '_ {
        self.spans.iter().copied()
    }
}

/// The state of bump allocation within a shard.
///
/// Bump allocation hands out consecutive units from the active chunk. Every chunk before the cursor has backing
/// storage. Only [`Active`](Self::Active) points to an allocated chunk whose unused end (its tail) can move into
/// [`FreeSpans`]. [`Unallocated`](Self::Unallocated) still has a null chunk pointer, so its space never enters
/// [`FreeSpans`].
///
/// `chunk` uses `u32` so `chunk + 1` can equal the chunk count (up to 65,536) without overflowing. [`Addr`] packs a
/// 16-bit chunk into 4 bytes, and [`FreeSpan`] stores a `u16` chunk in 6 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BumpCursor {
    /// The chunk pointer at `chunk` is null and waits for its first allocation.
    Unallocated { chunk: u32 },

    /// The chunk at `chunk` is allocated, with `0 < unit < chunk_units(chunk)` so at least one unit remains.
    Active { chunk: u32, unit: u16 },

    /// No bump space remains in this shard.
    Exhausted,
}
