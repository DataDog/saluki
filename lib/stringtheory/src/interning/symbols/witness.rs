//! Thread-local two-hit admission witness.
//!
//! This module depends only on `layout`. Each thread allocates one direct-mapped array of [`WITNESS_COUNT`] 8-byte
//! fingerprints on its first [`Witness::seen`] call and frees it on thread exit. A first sighting writes its
//! fingerprint and returns `None` without taking a shard write lock, keeping one-off strings out of shared storage.

use std::{
    cell::RefCell,
    mem,
    sync::atomic::{AtomicUsize, Ordering},
};

use super::layout::{WITNESS_COUNT, WITNESS_SLOT_BYTES};

const _: () = {
    assert!(mem::size_of::<Witness>() == WITNESS_SLOT_BYTES);
};

/// Counter that hands out a unique ID to each symbol table instance.
///
/// A process never reuses a table ID.
static NEXT_TABLE: AtomicUsize = AtomicUsize::new(1);

thread_local! {
    /// Per-thread witness slots, shared across tables and allocated on first use.
    static WITNESSES: RefCell<Box<[Witness]>> = RefCell::new(vec![Witness::EMPTY; WITNESS_COUNT].into_boxed_slice());
}

/// Allocates a unique table ID for mixing into witness fingerprints.
pub(super) fn next_table_id() -> usize {
    NEXT_TABLE.fetch_add(1, Ordering::Relaxed)
}

/// A 64-bit fingerprint of one first sighting in the current thread.
///
/// Bit 0 is always 1 for a populated slot, so `0` unambiguously marks an empty slot. Mixing the string hash with the
/// unique `table` ID reduces cross-table slot collisions on the same thread. Each slot is 8 bytes.
#[derive(Clone, Copy)]
pub(super) struct Witness(u64);

impl Witness {
    /// An empty slot that matches no sighting.
    const EMPTY: Self = Self(0);

    /// Returns `true` if the current thread saw the same `(table, hash)` fingerprint at the last use of its slot.
    ///
    /// The low bits of `hash` select the slot (`hash & (WITNESS_COUNT - 1)`). On a miss, this method overwrites the
    /// slot with the new fingerprint and returns `false`. On a hit, the slot stays unchanged.
    #[inline]
    pub(super) fn seen(table: usize, hash: u64) -> bool {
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
