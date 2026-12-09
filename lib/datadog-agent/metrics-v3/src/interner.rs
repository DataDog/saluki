//! Exact dictionary indexing over the writer's contiguous column buffers.
//!
//! V3 dictionary IDs start at 1 for each payload. ID 0 represents an empty or absent value.
//!
//! # Design
//!
//! The caller stores keys in an append-only arena. The index stores offsets, not pointers, so the arena can grow.
//! This avoids a second copy of each key but requires the caller to keep indexed ranges intact until reset.
//! Reset both the index and arena between payloads to reuse their allocations and start IDs again at 1.

use std::hash::{BuildHasher, Hash};

use hashbrown::{hash_table::Entry, HashTable};

#[derive(Clone, Copy, Debug)]
struct Record {
    hash: u64,
    start: usize,
    len: usize,
    id: i64,
}

/// An exact dictionary index for one caller-owned arena.
#[derive(Debug, Default)]
pub(crate) struct Interner {
    index: HashTable<Record>,
    hasher: foldhash::fast::RandomState,
}

impl Interner {
    /// Looks up the 1-based ID for a key or assigns the next ID on a miss.
    ///
    /// Returns `(id, is_new)`, where `is_new` is `true` only when this call inserts the key.
    /// On a miss, `prefix` appends the framing and the interner appends the key bytes or elements.
    /// Keep the same arena and preserve its indexed ranges until `clear`.
    pub fn get_or_insert<T: Copy + Eq + Hash>(
        &mut self, key: &[T], arena: &mut Vec<T>, prefix: impl FnOnce(&mut Vec<T>),
    ) -> (i64, bool) {
        let (record, is_new) = self.intern(key, arena, prefix);
        (record.id, is_new)
    }

    fn intern<T: Copy + Eq + Hash>(
        &mut self, key: &[T], arena: &mut Vec<T>, prefix: impl FnOnce(&mut Vec<T>),
    ) -> (Record, bool) {
        let hash = self.hasher.hash_one(key);
        let next_id = self.index.len() as i64 + 1;
        match self.index.entry(
            hash,
            |record| record.hash == hash && arena[record.start..record.start + record.len] == *key,
            |record| record.hash,
        ) {
            Entry::Occupied(entry) => (*entry.get(), false),
            Entry::Vacant(entry) => {
                prefix(arena);
                let start = arena.len();
                arena.extend_from_slice(key);
                let record = Record {
                    hash,
                    start,
                    len: key.len(),
                    id: next_id,
                };
                entry.insert(record);
                (record, true)
            }
        }
    }

    /// Clears dictionary IDs without releasing their backing storage.
    ///
    /// Clear the arena before starting the next payload.
    pub fn clear(&mut self) {
        self.index.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interns_exact_slices_across_growth_and_clear() {
        let mut index = Interner::default();
        let mut arena = Vec::new();
        let prefix = |arena: &mut Vec<i64>| arena.push(-1);
        // IDs start at 1. A key that is a prefix of another key gets its own ID.
        assert_eq!(index.get_or_insert(&[1, 2], &mut arena, prefix), (1, true));
        assert_eq!(index.get_or_insert(&[1], &mut arena, prefix), (2, true));
        for n in 3..256 {
            assert_eq!(index.get_or_insert(&[n, n + 1], &mut arena, prefix), (n, true));
        }
        // Arena and index growth do not invalidate an earlier key or duplicate its framing.
        assert_eq!(index.get_or_insert(&[1, 2], &mut arena, prefix), (1, false));
        assert_eq!(&arena[..5], &[-1, 1, 2, -1, 1]);

        // Clearing both structures restarts the IDs and preserves the backing allocations for reuse.
        index.clear();
        arena.clear();
        assert_eq!(index.get_or_insert(&[1], &mut arena, prefix), (1, true));
        assert_eq!(arena, [-1, 1]);
    }
}
