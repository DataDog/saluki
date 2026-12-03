//! Property-based and concurrency tests for [`SymbolTable`](super::SymbolTable) and its storage primitives.

use std::{
    collections::HashMap,
    hash::BuildHasher,
    sync::{atomic::Ordering, Barrier},
    thread,
};

use proptest::prelude::*;

use super::{
    shard::Shard,
    storage::{Addr, BumpCursor, FreeSpan, FreeSpans, Record},
    table_hash, Symbol, SymbolTable, CHUNK_UNITS, MAX_SYMBOL_BYTES, MIN_FILTER_REFRESH_REMOVALS, RECORD_ALIGN,
    SHARD_BITS, SHARD_COUNT,
};

#[derive(Clone, Debug)]
enum FreeSpanOp {
    Insert {
        chunk: u16,
        high_window: bool,
        offset: u16,
        len: u16,
    },
    Take {
        units: u16,
    },
    TakeEndingAt {
        chunk: u16,
        high_window: bool,
        end_offset: u16,
        min_units: u16,
    },
}

#[derive(Clone, Debug)]
enum ShardOp {
    Reserve { units: u16 },
    Release { live_index: usize },
}

#[derive(Clone, Debug)]
enum TableOp {
    Intern { str_index: usize },
    Clone { handle_index: usize },
    Drop { handle_index: usize },
}

fn arb_free_span_op() -> impl Strategy<Value = FreeSpanOp> {
    prop_oneof![
        (0u16..3, any::<bool>(), 0u16..12, 1u16..=6).prop_map(|(chunk, high_window, offset, len)| FreeSpanOp::Insert {
            chunk,
            high_window,
            offset,
            len,
        }),
        (1u16..=12).prop_map(|units| FreeSpanOp::Take { units }),
        (0u16..3, any::<bool>(), 1u16..=12, 1u16..=8).prop_map(|(chunk, high_window, end_offset, min_units)| {
            FreeSpanOp::TakeEndingAt {
                chunk,
                high_window,
                end_offset,
                min_units,
            }
        }),
    ]
}

fn arb_shard_capacity() -> impl Strategy<Value = usize> {
    prop_oneof![
        Just(0usize),
        (1usize..=64).prop_map(|units| units * RECORD_ALIGN),
        ((CHUNK_UNITS - 8)..=(CHUNK_UNITS + 32)).prop_map(|units| units * RECORD_ALIGN),
        ((2 * CHUNK_UNITS - 8)..=(2 * CHUNK_UNITS + 32)).prop_map(|units| units * RECORD_ALIGN),
    ]
}

fn arb_shard_op() -> impl Strategy<Value = ShardOp> {
    prop_oneof![
        3 => prop_oneof![
            4 => 1u16..=66,
            1 => (CHUNK_UNITS as u16 - 12)..=(CHUNK_UNITS as u16),
        ]
        .prop_map(|units| ShardOp::Reserve { units }),
        2 => any::<usize>().prop_map(|live_index| ShardOp::Release { live_index }),
    ]
}

fn arb_table_capacity() -> impl Strategy<Value = usize> {
    prop_oneof![
        Just(0usize),
        1usize..=80,
        (16usize..=64).prop_map(|units| units * RECORD_ALIGN * SHARD_COUNT),
        Just(64 * 1024),
    ]
}

fn arb_symbol_pool() -> impl Strategy<Value = Vec<String>> {
    let candidate = prop_oneof![
        Just(String::new()),
        "[a-z0-9:_-]{1,24}",
        Just("αβγδεζηθ".to_string()),
        Just("m".repeat(MAX_SYMBOL_BYTES)),
        Just("o".repeat(MAX_SYMBOL_BYTES + 1)),
    ];
    prop::collection::vec(candidate, 6..=20)
}

fn arb_table_op() -> impl Strategy<Value = TableOp> {
    prop_oneof![
        4 => any::<usize>().prop_map(|str_index| TableOp::Intern { str_index }),
        2 => any::<usize>().prop_map(|handle_index| TableOp::Clone { handle_index }),
        2 => any::<usize>().prop_map(|handle_index| TableOp::Drop { handle_index }),
    ]
}

/// Computes all maximal contiguous free runs in `model`, ordered by `(chunk, unit)`.
fn model_maximal_runs(model: &[Vec<bool>]) -> Vec<FreeSpan> {
    let mut runs = Vec::new();
    for (chunk, bits) in model.iter().enumerate() {
        let mut unit = 0;
        while unit < bits.len() {
            if !bits[unit] {
                unit += 1;
                continue;
            }
            let start = unit;
            while unit < bits.len() && bits[unit] {
                unit += 1;
            }
            runs.push(FreeSpan::new(chunk as u16, start as u16, (unit - start) as u16));
        }
    }
    runs
}

/// Verifies every allocator invariant on `shard`: bounds, allocation status, non-overlap, and exact unit conservation.
fn assert_shard_invariants(shard: &Shard, live: &[(Addr, u16)]) {
    let state = shard.state.read().unwrap();
    let chunk_count = shard.chunk_count();
    let mut occupancy: Vec<Vec<u8>> = (0..chunk_count)
        .map(|c| vec![0u8; shard.chunk_units(c) as usize])
        .collect();

    let mut live_units = 0usize;
    for &(addr, units) in live {
        let chunk = addr.chunk();
        let unit = addr.unit();
        assert!(chunk < chunk_count);
        assert!(shard.is_chunk_allocated(chunk));
        let end = unit + units as usize;
        assert!(end <= shard.chunk_units(chunk) as usize);
        for cell in &mut occupancy[chunk][unit..end] {
            assert_eq!(*cell, 0, "live reservation overlaps another region");
            *cell = 1;
        }
        live_units += units as usize;
    }

    let mut free_units = 0usize;
    let mut prev_span: Option<FreeSpan> = None;
    for span in state.free.iter() {
        let chunk = span.chunk() as usize;
        let unit = span.unit() as usize;
        let units = span.units() as usize;
        assert!(chunk < chunk_count);
        assert!(shard.is_chunk_allocated(chunk));
        assert!(units > 0);
        let end = unit + units;
        assert!(end <= shard.chunk_units(chunk) as usize);
        if let Some(prev) = prev_span {
            if prev.chunk() == span.chunk() {
                assert!(
                    prev.unit() + prev.units() < span.unit(),
                    "free spans in the same chunk must be disjoint and maximal"
                );
            }
        }
        prev_span = Some(span);
        for cell in &mut occupancy[chunk][unit..end] {
            assert_eq!(*cell, 0, "free span overlaps another region");
            *cell = 2;
        }
        free_units += units;
    }

    let bump_units = match state.bump() {
        BumpCursor::Unallocated { chunk } => {
            let start = chunk as usize;
            assert!(start < chunk_count);
            for c in start..chunk_count {
                assert!(!shard.is_chunk_allocated(c), "future chunk {c} allocated early");
            }
            (start..chunk_count).map(|c| shard.chunk_units(c) as usize).sum()
        }
        BumpCursor::Active { chunk, unit } => {
            let active = chunk as usize;
            assert!(active < chunk_count);
            assert!(shard.is_chunk_allocated(active));
            let chunk_len = shard.chunk_units(active) as usize;
            let start = unit as usize;
            assert!(start > 0 && start < chunk_len);
            for cell in &mut occupancy[active][start..chunk_len] {
                assert_eq!(*cell, 0, "active bump tail overlaps live or free span");
                *cell = 3;
            }
            for c in (active + 1)..chunk_count {
                assert!(!shard.is_chunk_allocated(c), "future chunk {c} allocated early");
            }
            (chunk_len - start)
                + ((active + 1)..chunk_count)
                    .map(|c| shard.chunk_units(c) as usize)
                    .sum::<usize>()
        }
        BumpCursor::Exhausted => 0,
    };

    assert_eq!(live_units + free_units + bump_units, shard.capacity / RECORD_ALIGN);
}

proptest! {
    #[test]
    #[cfg_attr(miri, ignore)]
    fn property_test_addr_round_trips_all_valid_coordinates(
        shard in 0..SHARD_COUNT,
        chunk in any::<u16>(),
        unit in 0..(CHUNK_UNITS as u16),
    ) {
        let addr = Addr::new(chunk, unit);
        prop_assert_eq!(addr.chunk(), chunk as usize);
        prop_assert_eq!(addr.chunk_u16(), chunk);
        prop_assert_eq!(addr.unit(), unit as usize);
        prop_assert_eq!(addr.unit_u16(), unit);

        let id = addr.into_id(shard);
        prop_assert_eq!((id >> (32 - SHARD_BITS)) as usize, shard);
        prop_assert_eq!(Addr::from_id(id), addr);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn property_test_free_spans_match_chunk_bitmap_model(
        ops in prop::collection::vec(arb_free_span_op(), 1..=80),
    ) {
        let mut free = FreeSpans::default();
        let mut model = vec![vec![false; CHUNK_UNITS]; 3];

        for op in ops {
            match op {
                FreeSpanOp::Insert {
                    chunk,
                    high_window,
                    offset,
                    len,
                } => {
                    let base = if high_window { (CHUNK_UNITS - 12) as u16 } else { 0 };
                    let start = (base + offset) as usize;
                    let limit = (start + len as usize).min(CHUNK_UNITS);
                    let bits = &mut model[chunk as usize];
                    // Clip to the contiguous currently-busy run beginning at `start` so every insert is valid.
                    let mut end = start;
                    while end < limit && !bits[end] {
                        end += 1;
                    }
                    if end > start {
                        for bit in &mut bits[start..end] {
                            *bit = true;
                        }
                        free.insert(FreeSpan::new(chunk, start as u16, (end - start) as u16));
                    }
                }
                FreeSpanOp::Take { units } => {
                    let expected = model_maximal_runs(&model)
                        .into_iter()
                        .find(|span| span.units() >= units)
                        .map(|span| Addr::new(span.chunk(), span.unit()));
                    let actual = free.take(units);
                    prop_assert_eq!(actual, expected);
                    if let Some(addr) = expected {
                        let bits = &mut model[addr.chunk()];
                        for bit in &mut bits[addr.unit()..(addr.unit() + units as usize)] {
                            *bit = false;
                        }
                    }
                }
                FreeSpanOp::TakeEndingAt {
                    chunk,
                    high_window,
                    end_offset,
                    min_units,
                } => {
                    let base = if high_window { (CHUNK_UNITS - 12) as u16 } else { 0 };
                    let end_unit = base + end_offset;
                    let expected = model_maximal_runs(&model).into_iter().find(|span| {
                        span.chunk() == chunk && span.unit() + span.units() == end_unit && span.units() >= min_units
                    });
                    let actual = free.take_ending_at(chunk, end_unit, min_units);
                    prop_assert_eq!(actual, expected);
                    if let Some(span) = expected {
                        let bits = &mut model[span.chunk() as usize];
                        let start = span.unit() as usize;
                        for bit in &mut bits[start..(start + span.units() as usize)] {
                            *bit = false;
                        }
                    }
                }
            }

            let actual_runs: Vec<FreeSpan> = free.iter().collect();
            prop_assert_eq!(actual_runs, model_maximal_runs(&model));
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn property_test_shard_allocator_conserves_space_and_never_overlaps(
        capacity in arb_shard_capacity(),
        ops in prop::collection::vec(arb_shard_op(), 1..=60),
    ) {
        let shard = Shard::new(capacity);
        let mut live: Vec<(Addr, u16)> = Vec::new();
        assert_shard_invariants(&shard, &live);

        for op in ops {
            match op {
                ShardOp::Reserve { units } => {
                    let mut state = shard.state.write().unwrap();
                    if let Some(addr) = shard.reserve(&mut state, units) {
                        live.push((addr, units));
                    }
                }
                ShardOp::Release { live_index } => {
                    if !live.is_empty() {
                        let (addr, units) = live.swap_remove(live_index % live.len());
                        let mut state = shard.state.write().unwrap();
                        state.free.insert(FreeSpan::new(addr.chunk_u16(), addr.unit_u16(), units));
                    }
                }
            }
            assert_shard_invariants(&shard, &live);
        }

        // Release every remaining reservation and verify full single-chunk recovery via active-tail coalescing.
        {
            let mut state = shard.state.write().unwrap();
            for (addr, units) in live.drain(..) {
                state.free.insert(FreeSpan::new(addr.chunk_u16(), addr.unit_u16(), units));
            }
        }
        assert_shard_invariants(&shard, &live);

        if shard.chunk_count() == 1 && shard.capacity > 0 {
            let full_units = shard.chunk_units(0);
            let mut state = shard.state.write().unwrap();
            let addr = shard.reserve(&mut state, full_units);
            prop_assert_eq!(addr, Some(Addr::new(0, 0)));
            live.push((Addr::new(0, 0), full_units));
            drop(state);
            assert_shard_invariants(&shard, &live);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn property_test_symbol_table_matches_reference_model(
        capacity in arb_table_capacity(),
        pool in arb_symbol_pool(),
        ops in prop::collection::vec(arb_table_op(), 1..=80),
    ) {
        let table = SymbolTable::new(capacity);
        prop_assert!(table.capacity_bytes() <= capacity);
        prop_assert_eq!(table.capacity_bytes() % RECORD_ALIGN, 0);

        let mut handles: Vec<(String, Symbol<'_>)> = Vec::new();
        let mut live_by_str: HashMap<String, (u32, usize)> = HashMap::new();
        let mut live_by_id: HashMap<u32, String> = HashMap::new();

        for op in ops {
            match op {
                TableOp::Intern { str_index } => {
                    let text = &pool[str_index % pool.len()];
                    let result = table.try_intern(text);
                    if text.len() > MAX_SYMBOL_BYTES {
                        prop_assert!(result.is_none());
                    } else if let Some(&(expected_id, _)) = live_by_str.get(text) {
                        let sym = result.expect("already-live symbol must return its existing handle");
                        prop_assert_eq!(sym.id(), expected_id);
                        prop_assert_eq!(&*sym, text.as_str());
                        live_by_str.get_mut(text).unwrap().1 += 1;
                        handles.push((text.clone(), sym));
                    } else if let Some(sym) = result {
                        prop_assert_eq!(&*sym, text.as_str());
                        let id = sym.id();
                        prop_assert!(live_by_id.insert(id, text.clone()).is_none());
                        live_by_str.insert(text.clone(), (id, 1));
                        handles.push((text.clone(), sym));
                    }
                }
                TableOp::Clone { handle_index } => {
                    if !handles.is_empty() {
                        let (text, sym) = &handles[handle_index % handles.len()];
                        let cloned = sym.clone();
                        prop_assert_eq!(cloned.id(), sym.id());
                        prop_assert_eq!(&*cloned, text.as_str());
                        live_by_str.get_mut(text).unwrap().1 += 1;
                        handles.push((text.clone(), cloned));
                    }
                }
                TableOp::Drop { handle_index } => {
                    if !handles.is_empty() {
                        let (text, sym) = handles.swap_remove(handle_index % handles.len());
                        let id = sym.id();
                        drop(sym);
                        let entry = live_by_str.get_mut(&text).unwrap();
                        entry.1 -= 1;
                        if entry.1 == 0 {
                            live_by_str.remove(&text);
                            let removed = live_by_id.remove(&id);
                            prop_assert_eq!(removed.as_deref(), Some(text.as_str()));
                        }
                    }
                }
            }

            let expected_bytes: usize = live_by_str
                .keys()
                .map(|s| Record::allocation_size(s.len()))
                .sum();
            prop_assert_eq!(table.len(), live_by_str.len());
            prop_assert_eq!(table.is_empty(), live_by_str.is_empty());
            prop_assert_eq!(table.len_bytes(), expected_bytes);
            prop_assert!(table.len_bytes() <= table.capacity_bytes());
            for (text, sym) in &handles {
                prop_assert_eq!(&**sym, text.as_str());
            }
        }

        handles.clear();
        prop_assert!(table.is_empty());
        prop_assert_eq!(table.len(), 0);
        prop_assert_eq!(table.len_bytes(), 0);
    }
}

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
fn table_hash_moves_shard_bits_out_of_control_tag_and_low_buckets() {
    // Rotating the top 4 shard bits (`0xF000_...`) right by 7 places them at bits 53 to 56, leaving both the top 7
    // control-tag bits and the low 53 bucket-index bits clear.
    assert_eq!(table_hash(0xF000_0000_0000_0000), 0x01E0_0000_0000_0000);
}
