//! Unit and concurrency tests for [`SymbolTable`](super::SymbolTable) and its storage primitives.

use std::{
    hash::BuildHasher,
    sync::{atomic::Ordering, Barrier},
    thread,
};

use super::{
    layout::{
        table_hash, TableLayout, TableParams, CHUNK_BYTES, CHUNK_UNITS, HEADER_BYTES, LAYOUT, MAX_SYMBOL_BYTES,
        MIN_FILTER_REFRESH_REMOVALS, SHARD_BITS, SHARD_COUNT,
    },
    shard::Shard,
    storage::{Addr, BumpCursor, FreeSpan, FreeSpans, Record},
    SymbolTable,
};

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
    assert!(table.shards.iter().all(Shard::all_chunks_unallocated));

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
fn free_spans_merge_within_chunk_but_never_across_chunks() {
    let mut free = FreeSpans::default();
    let tail_unit = (CHUNK_UNITS - 4) as u16;

    // Left-only merge: (0..4) + (4..8) -> (0..8).
    free.insert(FreeSpan::new(0, 0, 4));
    free.insert(FreeSpan::new(0, 4, 4));
    assert_eq!(free.len(), 1);
    assert_eq!(free.take(8), Some(Addr::new(0, 0)));
    assert!(free.is_empty());

    // Right-only merge: (4..8) + (0..4) -> (0..8).
    free.insert(FreeSpan::new(0, 4, 4));
    free.insert(FreeSpan::new(0, 0, 4));
    assert_eq!(free.len(), 1);
    assert_eq!(free.take(8), Some(Addr::new(0, 0)));
    assert!(free.is_empty());

    // Three-way merge: (0..4) + (8..12) + (4..8) -> (0..12).
    free.insert(FreeSpan::new(0, 0, 4));
    free.insert(FreeSpan::new(0, 8, 4));
    free.insert(FreeSpan::new(0, 4, 4));
    assert_eq!(free.len(), 1);
    assert_eq!(free.take(12), Some(Addr::new(0, 0)));
    assert!(free.is_empty());

    // Adjacent spans at the end of chunk 0 and start of chunk 1 stay separate in both insertion orders.
    free.insert(FreeSpan::new(0, tail_unit, 4));
    free.insert(FreeSpan::new(1, 0, 8));
    assert_eq!(free.len(), 2);
    assert_eq!(free.take(10), None);
    assert_eq!(free.take(4), Some(Addr::new(0, tail_unit)));
    assert_eq!(free.take(8), Some(Addr::new(1, 0)));
    assert!(free.is_empty());

    free.insert(FreeSpan::new(1, 0, 8));
    free.insert(FreeSpan::new(0, tail_unit, 4));
    assert_eq!(free.len(), 2);
    assert_eq!(free.take(10), None);

    // A span before chunk 0's tail merges with it without crossing into chunk 1.
    free.insert(FreeSpan::new(0, tail_unit - 4, 4));
    assert_eq!(free.len(), 2);
    assert_eq!(free.take(8), Some(Addr::new(0, tail_unit - 4)));
    assert_eq!(free.take(8), Some(Addr::new(1, 0)));
    assert!(free.is_empty());
}

#[test]
fn oversized_request_preserves_unallocated_partial_chunk_and_active_tail() {
    let shard = Shard::new(CHUNK_BYTES + 16);
    let mut state = shard.state.write().unwrap();
    let tail_unit = (CHUNK_UNITS - 4) as u16;

    assert_eq!(shard.reserve(&mut state, tail_unit), Some(Addr::new(0, 0)));
    // Chunk 0 has 4 units left and chunk 1 holds 4 units. An 8-unit request fails without spilling or allocating
    // chunk 1.
    assert_eq!(shard.reserve(&mut state, 8), None);
    assert!(!shard.is_chunk_allocated(1));
    assert!(state.free.is_empty());

    // A 4-unit request fills chunk 0 exactly and leaves chunk 1 unallocated.
    assert_eq!(shard.reserve(&mut state, 4), Some(Addr::new(0, tail_unit)));
    assert_eq!(state.bump(), BumpCursor::Unallocated { chunk: 1 });
    assert!(!shard.is_chunk_allocated(1));

    // An oversized request against unallocated chunk 1 fails without allocating or exhausting it.
    assert_eq!(shard.reserve(&mut state, 8), None);
    assert_eq!(state.bump(), BumpCursor::Unallocated { chunk: 1 });
    assert!(!shard.is_chunk_allocated(1));

    // A fitting request allocates chunk 1 and exhausts the shard.
    assert_eq!(shard.reserve(&mut state, 4), Some(Addr::new(1, 0)));
    assert_eq!(state.bump(), BumpCursor::Exhausted);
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

    let max_chunk = ((1u32 << LAYOUT.chunk_index_bits) - 1) as u16;
    let max_unit = (CHUNK_UNITS - 1) as u16;
    let max = Addr::new(max_chunk, max_unit);
    let max_id = max.into_id(SHARD_COUNT - 1);
    assert_eq!(max_id, u32::MAX);
    assert_eq!(Addr::from_id(max_id), max);
    assert_eq!(max.chunk(), max_chunk as usize);
    assert_eq!(max.unit(), max_unit as usize);
}

#[test]
fn released_record_merges_with_spilled_chunk_tail() {
    // Each shard gets `CHUNK_BYTES + 64` bytes, so a record can spill chunk 0's tail into chunk 1. Dropping the
    // preceding record must merge with that spilled tail to fit a larger combined record.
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

    // Rotating the top 4 shard bits (`0xF000_...`) right by 7 places them at bits 53 to 56, leaving both the top 7
    // control-tag bits and the low 53 bucket-index bits clear.
    assert_eq!(table_hash(0xF000_0000_0000_0000), 0x01E0_0000_0000_0000);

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
}

#[test]
fn released_span_before_active_tail_merges_for_larger_symbol() {
    // Dropping a small record in an otherwise empty 128-byte shard leaves a 12-byte free span beside a 116-byte active
    // tail. A 112-byte string (120-byte record) must combine both and admit.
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
fn active_tail_merge_respects_gaps_and_avoids_extra_chunk_allocation() {
    let shard = Shard::new(2 * CHUNK_BYTES);
    let mut state = shard.state.write().unwrap();
    let tail_unit = (CHUNK_UNITS - 4) as u16;

    // Reserve two records filling chunk 0 up to `tail_unit`, then free the first one so a live gap sits between the
    // free span and the active tail.
    assert_eq!(shard.reserve(&mut state, 4), Some(Addr::new(0, 0)));
    assert_eq!(shard.reserve(&mut state, tail_unit - 4), Some(Addr::new(0, 4)));
    state.free.insert(FreeSpan::new(0, 0, 4));
    // A non-adjacent span cannot merge with the active tail, so an 8-unit request spills the tail into chunk 1.
    assert_eq!(shard.reserve(&mut state, 8), Some(Addr::new(1, 0)));
    assert!(shard.is_chunk_allocated(1));

    // In a fresh shard, reserve two records up to `tail_unit` and free the second one so it sits right before the
    // active tail. An 8-unit request merges them and fills chunk 0 without allocating chunk 1.
    let shard = Shard::new(2 * CHUNK_BYTES);
    let mut state = shard.state.write().unwrap();
    assert_eq!(shard.reserve(&mut state, tail_unit - 4), Some(Addr::new(0, 0)));
    assert_eq!(shard.reserve(&mut state, 4), Some(Addr::new(0, tail_unit - 4)));
    state.free.insert(FreeSpan::new(0, tail_unit - 4, 4));
    assert_eq!(shard.reserve(&mut state, 8), Some(Addr::new(0, tail_unit - 4)));
    assert_eq!(state.bump(), BumpCursor::Unallocated { chunk: 1 });
    assert!(!shard.is_chunk_allocated(1));
    assert!(state.free.is_empty());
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
