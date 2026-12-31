//! A sharded cache of resolved contexts with inline idle expiry and live-context reuse.
//!
//! [`ContextResolver`](super::ContextResolver) uses this cache to return one shared [`Context`] for each
//! [`ContextCacheKey`]. The cache bounds the number of resident contexts, expires idle contexts, and keeps weak entries
//! for evicted contexts that another owner still holds.
//!
//! # Design
//!
//! The cache splits its entries over up to 64 shards. Each shard has its own [`RwLock`], so resolver threads that hit
//! different shards do not contend. Each shard starts on its own 64-byte cache line, so two shard locks never share a
//! line.
//!
//! A hit takes only the read lock of its shard. It records the access in the `AtomicU32` epoch of the slot, so hits
//! never need the write lock. A miss takes the write lock, checks the shard again, and then inserts the new context.
//!
//! ## Eviction
//!
//! A full shard evicts the least recently seen slot from a sample of 8 slots. A rotating cursor selects the sample.
//! This is a trade-off between eviction cost and eviction accuracy. The cache keeps no LRU list, so a hit does not
//! write to shared state other than its own epoch. The sample can miss the oldest slot in the shard, so a busy context
//! sometimes loses its slot before an older idle context.
//!
//! ## Idle expiration
//!
//! Each slot stores the whole second, counted from the creation of the cache, of its last access. Accesses read the
//! timestamp from [`get_coarse_monotonic_seconds`], which caches monotonic uptime in whole seconds and updates it every
//! 250 milliseconds. Because the clock is monotonic, wall-clock adjustments do not pause or trigger expiration. The
//! epoch is a `u32` that saturates at `u32::MAX` after about 136 years. A sweep runs once each second and removes a
//! slot when its epoch is older than the configured idle time. Because of the coarse clock lag, one-second resolution,
//! and sweep interval, expiration can happen up to 250 milliseconds early or about two seconds late.
//!
//! ## Live-context reuse
//!
//! Eviction or expiration of a context that another owner still holds, such as an aggregation row, keeps a weak entry
//! for it. The next lookup for the same key upgrades the weak entry and moves the context back into a resident slot.
//! Thus, the resolver returns the existing allocation and does not create a duplicate context with the same key.
//!
//! A weak entry whose context has dropped is dead. A dead weak entry keeps the whole context allocation alive, but not
//! the strings, origin tags, or lease that the context owns. This is a trade-off between lookup cost and memory: each
//! miss checks two weak entries, and each sweep checks at least a quarter of them. A dead entry thus stays only until
//! the next check finds it.
//!
//! ## Memory return
//!
//! After a sweep, a shard shrinks each of its vectors and its index when it uses a quarter or less of its capacity.
//! The new capacity is twice the current length. This hysteresis stops a shard from shrinking and growing again on
//! each small change in its length.
//!
//! # Layout
//!
//! Each shard keeps resident slots and leaving (weak) slots in two dense vectors. One hash table indexes both vectors.
//! Each index entry is a `u32`. Its high bit, `LEAVING_BIT`, selects the vector, and the other 31 bits are the
//! position in that vector:
//!
//! ```text
//!  index entry (u32)
//!  31            30                             0
//!  +-------------+------------------------------+
//!  | LEAVING_BIT |           position           |
//!  +-------------+------------------------------+
//!       0 => resident[position]  (resident, strong)
//!       1 => leaving[position]   (evicted, weak)
//!
//!  AlignedShard (64 B aligned)
//!  +-------------------------------------------------------------------------+
//!  | RwLock<Shard>                                                           |
//!  |                                                                         |
//!  |  index: HashTable<u32>      resident: Vec<ResidentSlot> (24 B each)     |
//!  |  +------------+             +-----+---------+-----------+               |
//!  |  | 0x00000001 |------------>| key | Context | last_seen | [1]           |
//!  |  | 0x80000000 |------+      +-----+---------+-----------+               |
//!  |  +------------+      |                                                  |
//!  |                      |      leaving: Vec<LeavingSlot> (16 B each)       |
//!  |                      |      +-----+------------+                        |
//!  |                      +----->| key | WeakPacked | [0]                    |
//!  |                             +-----+------------+                        |
//!  +-------------------------------------------------------------------------+
//! ```
//!
//! Removal uses `swap_remove` on the vector and then rewrites the index entry of the slot that moved. Thus, both
//! vectors stay dense, and a position never needs more than 31 bits.
//!
//! # Hash-bit split
//!
//! The shard and the hash table of the shard must use different bits of the 64-bit context hash. If they shared
//! bits, all keys in one shard would have the same value in those bits, and the table would see fewer distinct
//! buckets and control bytes. The low bits of the hash select the shard: 6 bits for 64 shards, and fewer bits for
//! fewer shards. `index_hash` rotates the hash right by 16 bits for the table, so those bits move to bits 48 to 53:
//!
//! ```text
//!  context hash        63                          16 15         6 5       0
//!                      +-----------------------------+------------+---------+
//!                      |                             |            |  shard  |
//!                      +-----------------------------+------------+---------+
//!
//!  index_hash          63      57 56   54 53     48 47                     0
//!  (rotate_right 16)   +---------+-------+---------+------------------------+
//!                      | h2 (7b) |       |  shard  |   bucket bits (h1)     |
//!                      +---------+-------+---------+------------------------+
//! ```
//!
//! `hashbrown` takes its 7-bit control byte from the top bits and its bucket from the low bits. Neither reaches bits
//! 48 to 53 until a table has 2^48 buckets, so the shard bits never bias the table.

use std::{
    hash::BuildHasher as _,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicU32, Ordering::Relaxed},
        Arc, Mutex, RwLock,
    },
    time::Duration,
};

use hashbrown::HashTable;
use saluki_common::{hash::NoopU64BuildHasher, sync::shutdown::ShutdownHandle, time::get_coarse_monotonic_seconds};
use tokio::{pin, select, task::consume_budget, time::sleep};

use super::{hash::ContextCacheKey, packed::WeakPacked, Context};
use crate::{
    cache::Telemetry,
    runtime::{self, ScopeGuard},
};

/// The maximum number of shards.
///
/// More shards reduce lock contention between resolver threads. Each shard costs one 64-byte aligned lock and three
/// empty collections, so 64 shards keep the fixed cost of a cache small.
const MAX_SHARDS: usize = 64;

/// The smallest number of slots in one shard.
///
/// The cache adds shards only while each shard keeps at least this many slots. Thus, each shard has enough slots for
/// sampled eviction to find an idle victim. A limit below this value gets one shard.
const MIN_SHARD_CAPACITY: usize = 32;

/// The number of slots that eviction compares to find the least recently seen slot.
///
/// A larger sample evicts more accurately, but each eviction reads more slots under the write lock.
const EVICTION_SAMPLE_SIZE: usize = 8;

/// The time between two idle-expiration or telemetry sweeps.
///
/// This value is also the resolution of the access epoch.
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);

/// The high bit of an index entry. It selects which slot vector the entry points to.
///
/// A clear bit points into `Shard::resident`. A set bit points into `Shard::leaving`.
const LEAVING_BIT: u32 = 1 << 31;

/// The maximum number of index entries in one shard.
///
/// A position must fit in the 31 bits below `LEAVING_BIT`. A resident slot can become a leaving slot when the cache
/// evicts it, so this limit applies to the sum of both vectors.
const SHARD_ENTRY_LIMIT: usize = LEAVING_BIT as usize;

/// The number of leaving slots that each miss checks for a dropped context.
///
/// A miss already holds the write lock, so this check costs little. It removes dead leaving slots between sweeps.
const LEAVING_PROBE_BUDGET: usize = 2;

/// The smallest number of leaving slots that each sweep checks.
///
/// A sweep checks a quarter of the leaving slots, or this number if it is larger.
const LEAVING_SWEEP_MINIMUM: usize = 64;

/// The number of scanned slots that charges one unit of cooperative task budget during an expiration sweep.
///
/// Charging by scanned work lets small caches finish a sweep without yielding, while large sweeps yield before they
/// starve other tasks on the same runtime worker.
const SWEEP_BUDGET_SLOTS: usize = 256;

/// A sharded cache of resolved contexts.
///
/// Clones share the same shards. See the module documentation for the design.
#[derive(Clone)]
pub(super) struct ContextCache {
    /// The shards and the shared telemetry. The background tasks hold their own references to this state.
    state: Arc<State>,

    /// The expiration and telemetry tasks of the cache, if it has any.
    ///
    /// Every clone shares this guard. Thus, the tasks stop when the last clone drops.
    _drivers: Option<Arc<ScopeGuard>>,
}

impl ContextCache {
    /// Creates a cache that holds up to `limit` resident contexts.
    ///
    /// The cache splits `limit` over a power-of-two number of shards, and the first shards get one extra slot for the
    /// remainder. If `idle` is set, a background task expires contexts that nobody resolved for that long. If
    /// telemetry is enabled, a background task reports the number of resident contexts once each second.
    pub(super) fn new(
        identifier: String, limit: NonZeroUsize, idle: Option<Duration>, telemetry_enabled: bool,
    ) -> Self {
        let limit = limit.get();
        let shard_count = 1 << (limit / MIN_SHARD_CAPACITY).clamp(1, MAX_SHARDS).ilog2();
        let shards = (0..shard_count)
            .map(|i| {
                let limit = limit / shard_count + usize::from(i < limit % shard_count);
                AlignedShard(RwLock::new(Shard::new(limit.min(SHARD_ENTRY_LIMIT))))
            })
            .collect();
        let telemetry = Telemetry::new(identifier.clone());
        telemetry.weight_limit().set(limit as f64);
        let state = Arc::new(State {
            shards,
            start_secs: get_coarse_monotonic_seconds(),
            telemetry,
            telemetry_update: Mutex::new(()),
            telemetry_enabled,
        });

        let drivers = (idle.is_some() || telemetry_enabled).then(|| {
            let mut drivers = runtime::scope::nested_or_detached(format!("cache_{identifier}"));
            if let Some(idle) = idle {
                let state = Arc::clone(&state);
                drivers.spawn(
                    runtime::worker_with_shutdown("expiration", move |shutdown| {
                        Arc::clone(&state).drive_expiration(idle, shutdown)
                    })
                    .build(),
                );
            }
            if telemetry_enabled {
                let state = Arc::clone(&state);
                drivers.spawn(
                    runtime::worker_with_shutdown("telemetry", move |shutdown| {
                        Arc::clone(&state).drive_telemetry(idle.is_none(), shutdown)
                    })
                    .build(),
                );
            }
            Arc::new(drivers)
        });

        Self {
            state,
            _drivers: drivers,
        }
    }

    /// Returns the context for `key`, and whether the context already existed.
    ///
    /// On a miss, this method upgrades a weak entry for `key` if its context is still alive. Otherwise, it calls
    /// `create` and inserts the result. A full shard evicts one slot first.
    ///
    /// Returns `None` if `create` returns `None`, or if the shard has `SHARD_ENTRY_LIMIT` index entries.
    pub(super) fn get_or_insert_with(
        &self, key: ContextCacheKey, create: impl FnOnce() -> Option<Context>,
    ) -> Option<(Context, bool)> {
        let state = &self.state;
        let hash = index_hash(key);
        // `index_hash` moved the low bits of the key to the top. Rotate them back to select the shard.
        let shard = &state.shards[hash.rotate_left(16) as usize & (state.shards.len() - 1)].0;
        {
            let shard = shard.read().unwrap();
            if let Some(slot) = shard.get(key, hash) {
                slot.touch(state.current_epoch());
                state.telemetry.hits_total().increment(1);
                return Some((slot.context.clone(), true));
            }
        }

        // Another thread can insert the same key between the two locks, so look again under the write lock.
        let mut shard = shard.write().unwrap();
        let position = shard.position(key, hash);
        if let Some(position) = position.filter(|&i| i & LEAVING_BIT == 0) {
            let slot = &shard.resident[position as usize];
            slot.touch(state.current_epoch());
            state.telemetry.hits_total().increment(1);
            return Some((slot.context.clone(), true));
        }

        state.telemetry.misses_total().increment(1);
        let leaving = position.and_then(|i| shard.take_leaving(i, hash));
        if !shard.leaving.is_empty() {
            shard.reap_leaving(LEAVING_PROBE_BUDGET);
        }
        let (context, existing) = if let Some(context) = leaving {
            (context, true)
        } else {
            // Every resident entry can need a weak slot when the cache evicts it. Thus, the index must have room for
            // every resident entry plus every weak entry.
            if shard.index.len() == SHARD_ENTRY_LIMIT {
                return None;
            }
            (create()?, false)
        };
        let evicted = shard.insert(key, hash, context.clone(), state.current_epoch());
        state.telemetry.items_inserted_total().increment(1);
        if evicted && state.telemetry_enabled {
            state.telemetry.items_evicted_total().increment(1);
        }
        Some((context, existing))
    }

    /// Removes every resident context whose only strong reference is the cache, and returns the number removed.
    ///
    /// The memory admission hook calls this method to free idle contexts under memory pressure. It also removes every
    /// dead weak entry and shrinks each shard. Contexts that another owner holds stay resident.
    pub(super) fn evict_idle_for_budget(&self) -> usize {
        let state = &self.state;
        let _telemetry = state.telemetry_update.lock().unwrap();
        let mut evicted = 0;
        let mut remaining = 0;
        for shard in &state.shards {
            let mut shard = shard.0.write().unwrap();
            evicted += shard.evict_idle_for_budget();
            remaining += shard.resident.len();
        }
        if state.telemetry_enabled {
            state.telemetry.current_items().set(remaining as f64);
            state.telemetry.current_weight().set(remaining as f64);
            state.telemetry.items_evicted_total().increment(evicted as u64);
        }
        evicted
    }
}

/// The state that all clones of a [`ContextCache`] and its background tasks share.
struct State {
    /// The shards. The length is a power of two between 1 and `MAX_SHARDS`.
    shards: Box<[AlignedShard]>,

    /// The coarse monotonic second at cache creation. Access epochs count whole seconds from this time.
    start_secs: u64,

    /// The cache metrics.
    telemetry: Telemetry,

    /// Serializes updates of the item gauges.
    ///
    /// The telemetry task and `ContextCache::evict_idle_for_budget` both count resident items and set the gauges.
    /// Without this lock, a stale count from one of them can overwrite a newer count from the other.
    telemetry_update: Mutex<()>,

    /// Whether the cache reports telemetry.
    telemetry_enabled: bool,
}

impl State {
    /// Returns the current coarse monotonic access epoch, in whole seconds since `State::start_secs`.
    fn current_epoch(&self) -> u32 {
        epoch(get_coarse_monotonic_seconds(), self.start_secs)
    }

    /// Expires idle contexts once each `SWEEP_INTERVAL` until shutdown.
    ///
    /// Each pass locks one shard at a time and consumes one unit of cooperative task budget per `SWEEP_BUDGET_SLOTS`
    /// scanned slots, so a large sweep does not starve other tasks on the runtime worker.
    async fn drive_expiration(self: Arc<Self>, idle: Duration, shutdown: ShutdownHandle) {
        pin!(shutdown);
        loop {
            select! {
                _ = &mut shutdown => break,
                _ = sleep(SWEEP_INTERVAL) => {}
            }

            let cutoff = expiration_cutoff(self.current_epoch(), idle);
            let mut expired = 0;
            let mut scanned_carry = 0;
            for shard in &self.shards {
                let (count, scanned) = shard.0.write().unwrap().sweep(cutoff);
                expired += count;
                scanned_carry += scanned;
                for _ in 0..scanned_carry / SWEEP_BUDGET_SLOTS {
                    consume_budget().await;
                }
                scanned_carry %= SWEEP_BUDGET_SLOTS;
            }
            if expired != 0 {
                self.telemetry.items_expired_total().increment(expired as u64);
                self.telemetry.items_removed_total().increment(expired as u64);
                self.telemetry.items_expired_batch_size().record(expired as f64);
            }
        }
    }

    /// Reports the number of resident contexts once each `SWEEP_INTERVAL` until shutdown.
    ///
    /// If `sweep_leaving` is `true`, this task also sweeps each shard that has leaving entries. The cache sets it when
    /// no expiration task runs, so dead leaving entries and spare capacity do not stay forever.
    async fn drive_telemetry(self: Arc<Self>, sweep_leaving: bool, shutdown: ShutdownHandle) {
        pin!(shutdown);
        loop {
            select! {
                _ = &mut shutdown => break,
                _ = sleep(SWEEP_INTERVAL) => {}
            }

            let _update = self.telemetry_update.lock().unwrap();
            let items: usize = self
                .shards
                .iter()
                .map(|shard| {
                    let read = shard.0.read().unwrap();
                    if !sweep_leaving || read.leaving.is_empty() {
                        return read.resident.len();
                    }
                    drop(read);
                    let mut write = shard.0.write().unwrap();
                    write.sweep(None);
                    write.resident.len()
                })
                .sum();
            self.telemetry.current_items().set(items as f64);
            self.telemetry.current_weight().set(items as f64);
        }
    }
}

/// Converts a monotonic timestamp in seconds to an access epoch relative to `start_secs`.
///
/// The epoch saturates at `0` if `now_secs < start_secs`, and at `u32::MAX` after about 136 years.
fn epoch(now_secs: u64, start_secs: u64) -> u32 {
    u32::try_from(now_secs.saturating_sub(start_secs)).unwrap_or(u32::MAX)
}

/// Returns the epoch before which a slot is idle, or `None` if no slot can be idle yet.
///
/// The cutoff rounds down. Thus, a sub-second `idle` duration does not round down to fewer whole seconds.
fn expiration_cutoff(now_epoch: u32, idle: Duration) -> Option<u32> {
    Duration::from_secs(u64::from(now_epoch))
        .checked_sub(idle)
        .map(|cutoff| u32::try_from(cutoff.as_secs()).unwrap_or(u32::MAX))
}

/// Returns the hash that the hash table of a shard uses for `key`.
///
/// See the module documentation for the bit split between the shard and the table.
fn index_hash(key: ContextCacheKey) -> u64 {
    // Keep the shard bits out of the table's bucket and control-byte selection.
    NoopU64BuildHasher.hash_one(key).rotate_right(16)
}

/// A shard aligned to a 64-byte cache line.
///
/// The alignment keeps the lock words of two shards on different cache lines. Thus, threads that lock different
/// shards do not slow each other down through false sharing.
#[repr(align(64))]
struct AlignedShard(RwLock<Shard>);

/// A resident context.
///
/// A slot is 24 bytes on 64-bit targets.
struct ResidentSlot {
    /// The key of the context. The shard compares keys and rebuilds index hashes from this field.
    key: ContextCacheKey,

    /// The strong reference that keeps the context resident.
    context: Context,

    /// The access epoch of the last hit or insert.
    ///
    /// Hits update this field under the read lock, so it is atomic. It only moves forward.
    last_seen: AtomicU32,
}

impl ResidentSlot {
    /// Records an access at epoch `now`.
    ///
    /// Concurrent hits can race under the read lock. The update keeps the largest epoch, so a late writer with an
    /// older epoch never moves `last_seen` back. `Relaxed` is enough: the epoch only guides eviction and expiration,
    /// and it orders no other memory.
    fn touch(&self, now: u32) {
        let _ = self
            .last_seen
            .fetch_update(Relaxed, Relaxed, |seen| (seen < now).then_some(now));
    }
}

/// A weak entry for an evicted context that another owner held at eviction time.
///
/// A leaving slot is 16 bytes on 64-bit targets. It keeps the context allocation alive, but not the payload of the
/// context. A lookup upgrades it, and `Shard::reap_leaving` removes it once its context drops.
struct LeavingSlot {
    /// The key of the context.
    key: ContextCacheKey,

    /// The weak reference to the context allocation.
    context: WeakPacked,
}

/// One lock-protected part of a [`ContextCache`].
struct Shard {
    /// The resident contexts, in no specific order.
    resident: Vec<ResidentSlot>,

    /// The evicted weak entries still held by another owner, in no specific order.
    leaving: Vec<LeavingSlot>,

    /// Maps a key to its position in `resident` or `leaving`. See `LEAVING_BIT` for the encoding.
    index: HashTable<u32>,

    /// The maximum length of `resident`. Leaving entries do not count toward this limit.
    limit: usize,

    /// The start of the next eviction sample in `resident`.
    ///
    /// The cursor moves forward by one sample on each eviction. Thus, successive evictions inspect different slots.
    next_eviction: usize,

    /// The next leaving entry that `Shard::reap_leaving` checks.
    next_leaving_probe: usize,
}

impl Shard {
    fn new(limit: usize) -> Self {
        Self {
            resident: Vec::new(),
            leaving: Vec::new(),
            index: HashTable::new(),
            limit,
            next_eviction: 0,
            next_leaving_probe: 0,
        }
    }

    /// Returns the index entry for `key`, which can point into `resident` or `leaving`.
    fn position(&self, key: ContextCacheKey, hash: u64) -> Option<u32> {
        self.index
            .find(hash, |&i| slot_key(&self.resident, &self.leaving, i) == key)
            .copied()
    }

    /// Returns the resident slot for `key`.
    ///
    /// Returns `None` if `key` is absent or has only a leaving entry. A leaving entry has `LEAVING_BIT` set, so its
    /// position is out of range for `resident`.
    fn get(&self, key: ContextCacheKey, hash: u64) -> Option<&ResidentSlot> {
        let position = self.position(key, hash)?;
        self.resident.get(position as usize)
    }

    /// Adds an index entry for a new slot at `position`.
    fn index_slot(&mut self, hash: u64, position: u32) {
        self.index.insert_unique(hash, position, |&i| {
            index_hash(slot_key(&self.resident, &self.leaving, i))
        });
    }

    /// Removes the leaving entry at `position`, and upgrades its context if the context is still alive.
    fn take_leaving(&mut self, position: u32, hash: u64) -> Option<Context> {
        let LeavingSlot { context, .. } = self.remove_leaving(position, hash);
        context.upgrade().map(|inner| Context { inner })
    }

    /// Inserts a resident context, and returns `true` if the shard evicted another slot to make room.
    fn insert(&mut self, key: ContextCacheKey, hash: u64, context: Context, now: u32) -> bool {
        let evicted = self.resident.len() == self.limit;
        if evicted {
            let victim = self.select_victim();
            self.remove(victim);
        }
        let position = self.resident.len() as u32;
        self.resident.push(ResidentSlot {
            key,
            context,
            last_seen: AtomicU32::new(now),
        });
        self.index_slot(hash, position);
        evicted
    }

    /// Returns the position of the least recently seen slot in the next eviction sample.
    fn select_victim(&mut self) -> usize {
        let len = self.resident.len();
        let start = self.next_eviction % len;
        let sample = len.min(EVICTION_SAMPLE_SIZE);
        self.next_eviction = start + sample;
        // Inspect a few entries so a busy context is less likely to lose its slot to a one-off context.
        (start..start + sample)
            .map(|i| i % len)
            .min_by_key(|&i| self.resident[i].last_seen.load(Relaxed))
            .unwrap()
    }

    /// Removes the resident slot at `position`.
    ///
    /// If another owner still holds the context, the index entry moves to a new weak entry. Otherwise, the index entry
    /// goes away, and the context drops unless a caller still holds a clone.
    fn remove(&mut self, position: usize) {
        let slot = &self.resident[position];
        let hash = index_hash(slot.key);
        let entry = self.index.find_entry(hash, |&i| i == position as u32).unwrap();
        // Keep weak pointers only for contexts that another owner can still use.
        //
        // A `Relaxed` load is enough here. The write lock stops this cache from handing out new strong references. If
        // the count is 1, the cache owns the only reference, so no other thread can raise it. If the count is larger,
        // another owner can drop its reference right after the load. That leaves a dead leaving entry, and
        // `Shard::reap_leaving` removes it later.
        if slot.context.inner.strong_count() > 1 {
            let leaving_position = self.leaving.len() as u32 | LEAVING_BIT;
            self.leaving.push(LeavingSlot {
                key: slot.key,
                context: slot.context.inner.downgrade(),
            });
            *entry.into_mut() = leaving_position;
        } else {
            entry.remove();
        }
        swap_remove_slot(&mut self.resident, &mut self.index, position as u32, |slot| slot.key);
    }

    /// Removes the leaving entry at `position`, which has `LEAVING_BIT` set, together with its index entry.
    fn remove_leaving(&mut self, position: u32, hash: u64) -> LeavingSlot {
        self.index.find_entry(hash, |&i| i == position).unwrap().remove();
        swap_remove_slot(&mut self.leaving, &mut self.index, position, |slot| slot.key)
    }

    /// Checks up to `budget` leaving entries, and removes each entry whose context has dropped.
    ///
    /// The probe cursor wraps around `leaving`. Thus, repeated calls with a small budget check every entry in turn.
    /// Returns the number of entries checked.
    fn reap_leaving(&mut self, budget: usize) -> usize {
        let probes = self.leaving.len().min(budget);
        for _ in 0..probes {
            if self.next_leaving_probe >= self.leaving.len() {
                self.next_leaving_probe = 0;
            }
            let slot = &self.leaving[self.next_leaving_probe];
            if slot.context.strong_count() == 0 {
                self.remove_leaving(self.next_leaving_probe as u32 | LEAVING_BIT, index_hash(slot.key));
            } else {
                self.next_leaving_probe += 1;
            }
        }
        probes
    }

    /// Expires the slots that were idle before `cutoff`, reaps dead leaving entries, and shrinks the shard.
    ///
    /// A `cutoff` of `None` skips expiration. Returns the number of expired slots and the total number of resident and
    /// leaving slots scanned.
    fn sweep(&mut self, cutoff: Option<u32>) -> (usize, usize) {
        let (expired, resident_scanned) = cutoff.map_or((0, 0), |cutoff| {
            let scanned = self.resident.len();
            (self.expire(cutoff), scanned)
        });
        // Check at least a quarter of the leaving slots during each sweep.
        let leaving_scanned = self.reap_leaving(self.leaving.len().div_ceil(4).max(LEAVING_SWEEP_MINIMUM));
        self.trim();
        (expired, resident_scanned + leaving_scanned)
    }

    /// Removes every resident context whose only strong reference is the cache, and returns the number removed.
    ///
    /// This method also reaps every dead leaving entry and shrinks the shard.
    fn evict_idle_for_budget(&mut self) -> usize {
        let before = self.resident.len();
        let mut i = 0;
        while let Some(slot) = self.resident.get(i) {
            // The write lock stops new strong references from this cache, so a count of 1 cannot rise.
            if slot.context.inner.strong_count() == 1 {
                self.remove(i);
            } else {
                i += 1;
            }
        }
        self.reap_leaving(self.leaving.len());
        self.trim();
        before - self.resident.len()
    }

    /// Shrinks each vector and the index when it uses a quarter or less of its capacity.
    ///
    /// The new capacity is twice the current length. The gap between the ¼ trigger and the 2× target is hysteresis:
    /// a shard must lose half of its new capacity again before the next shrink. Thus, a shard that changes size a
    /// little does not reallocate on each sweep.
    fn trim(&mut self) {
        if self.resident.len() <= self.resident.capacity() / 4 {
            self.resident.shrink_to(self.resident.len() * 2);
        }
        if self.leaving.len() <= self.leaving.capacity() / 4 {
            self.leaving.shrink_to(self.leaving.len() * 2);
        }
        if self.index.len() <= self.index.capacity() / 4 {
            self.index.shrink_to(self.index.len() * 2, |&i| {
                index_hash(slot_key(&self.resident, &self.leaving, i))
            });
        }
    }

    /// Removes each resident slot whose last access epoch is older than `cutoff`, and returns the number removed.
    fn expire(&mut self, cutoff: u32) -> usize {
        let before = self.resident.len();
        let mut i = 0;
        while let Some(slot) = self.resident.get_mut(i) {
            // Retain the cutoff epoch because the exact access time is unknown.
            if *slot.last_seen.get_mut() < cutoff {
                self.remove(i);
            } else {
                i += 1;
            }
        }
        before - self.resident.len()
    }
}

/// Returns the key of the slot that the index entry `position` points to.
fn slot_key(resident: &[ResidentSlot], leaving: &[LeavingSlot], position: u32) -> ContextCacheKey {
    if position & LEAVING_BIT == 0 {
        resident[position as usize].key
    } else {
        leaving[(position & !LEAVING_BIT) as usize].key
    }
}

/// Removes the slot at `position` from `slots`, and moves the last slot into the gap.
///
/// The index entry of the moved slot gets the new position. `position` keeps its `LEAVING_BIT`, so this function works
/// for both slot vectors.
///
/// # Panics
///
/// Panics if the index has no entry for the moved slot. The caller removes or redirects the index entry at `position`
/// before it calls this function. Otherwise, the lookup for the moved slot can find the stale entry.
fn swap_remove_slot<T>(
    slots: &mut Vec<T>, index: &mut HashTable<u32>, position: u32, key: impl FnOnce(&T) -> ContextCacheKey,
) -> T {
    let offset = (position & !LEAVING_BIT) as usize;
    let slot = slots.swap_remove(offset);
    if let Some(moved) = slots.get(offset) {
        let old_position = slots.len() as u32 | (position & LEAVING_BIT);
        *index.find_mut(index_hash(key(moved)), |&i| i == old_position).unwrap() = position;
    }
    slot
}

#[cfg(test)]
mod tests {
    use std::{sync::Barrier, thread};

    use saluki_common::collections::PrehashedHashSet;

    use super::*;
    use crate::data_model::event::metric::context::hash::hash_context_with_host_and_seen;
    use crate::data_model::event::metric::context::ContextResolverBuilder;

    /// Returns the key that the resolver uses to cache `context`.
    fn cache_key(context: &Context) -> ContextCacheKey {
        let mut seen = PrehashedHashSet::default();
        hash_context_with_host_and_seen(
            context.name(),
            context.host(),
            context.tags(),
            context.origin_tags(),
            &mut seen,
        )
        .cache
    }

    fn insert(shard: &mut Shard, name: &str, now: u32) -> bool {
        let context = Context::from_parts(name, crate::data_model::tags::TagSet::default());
        let key = cache_key(&context);
        shard.insert(key, index_hash(key), context, now)
    }

    fn get<'a>(shard: &'a Shard, name: &str) -> Option<&'a ResidentSlot> {
        let key = cache_key(&Context::from_parts(name, crate::data_model::tags::TagSet::default()));
        shard.get(key, index_hash(key))
    }

    #[test]
    fn evicts_at_capacity_and_keeps_hot_entries() {
        let mut shard = Shard::new(3);
        assert!(!insert(&mut shard, "hot", 0));
        assert!(!insert(&mut shard, "cold", 1));
        assert!(!insert(&mut shard, "recent", 2));
        get(&shard, "hot").unwrap().touch(3);

        assert!(insert(&mut shard, "new", 3));

        assert_eq!(shard.resident.len(), 3);
        assert!(get(&shard, "cold").is_none());
        for name in ["hot", "recent", "new"] {
            assert_eq!(get(&shard, name).unwrap().context.name(), name);
        }
    }

    #[test]
    fn epoch_offsets_from_start_and_saturates() {
        assert_eq!(epoch(1_000, 1_000), 0);
        assert_eq!(epoch(1_042, 1_000), 42);
        assert_eq!(epoch(999, 1_000), 0);
        assert_eq!(epoch(1_000 + u64::from(u32::MAX) + 10, 1_000), u32::MAX);
    }

    #[test]
    fn idle_expiration_uses_last_access_and_does_not_round_ttl_down() {
        let mut shard = Shard::new(3);
        let idle = Duration::from_millis(20_500);
        assert_eq!(expiration_cutoff(20, idle), None);
        insert(&mut shard, "touched", 1);
        insert(&mut shard, "untouched", 9);
        get(&shard, "touched").unwrap().touch(10);
        get(&shard, "touched").unwrap().touch(10);

        // At epoch 30, 30s - 20.5s = 9.5s (cutoff 9), so neither entry expires yet.
        let cutoff = expiration_cutoff(30, idle).unwrap();
        assert_eq!(shard.expire(cutoff), 0);

        let cutoff = expiration_cutoff(31, idle).unwrap();
        assert_eq!(shard.expire(cutoff), 1);
        assert!(get(&shard, "untouched").is_none());
        assert!(get(&shard, "touched").is_some());

        let cutoff = expiration_cutoff(32, idle).unwrap();
        assert_eq!(shard.expire(cutoff), 1);
        assert!(get(&shard, "touched").is_none());
    }

    #[test]
    fn drain_shrinks_storage_and_the_index_and_allows_regrowth() {
        let mut shard = Shard::new(256);
        for i in 0..256 {
            insert(&mut shard, &i.to_string(), u32::from(i < 8));
        }
        let resident = shard.resident.capacity();
        let index = shard.index.capacity();

        assert_eq!(shard.sweep(Some(0)), (0, 256));
        assert_eq!(shard.sweep(Some(1)), (248, 256));
        assert!(shard.resident.capacity() < resident / 2);
        assert!(shard.index.capacity() < index / 2);
        for i in 0..8 {
            assert!(get(&shard, &i.to_string()).is_some());
        }

        assert_eq!(shard.sweep(Some(2)), (8, 8));
        assert_eq!(shard.resident.capacity(), 0);
        assert_eq!(shard.index.capacity(), 0);
        assert!(!insert(&mut shard, "new", 2));
        assert!(get(&shard, "new").is_some());
    }

    #[test]
    fn pressure_evicts_idle_and_dead_weak_slots_but_preserves_live_identity() {
        let mut resolver = ContextResolverBuilder::for_tests()
            .with_cached_contexts_limit(64)
            .build();
        let held = resolver.resolve("held", ["env:prod"], None).unwrap();
        let idle = resolver.resolve("idle", ["env:prod"], None).unwrap();
        let idle_weak = idle.inner.downgrade();
        drop(idle);
        for i in 0..10 {
            resolver.resolve(format!("idle.{i}"), ["env:prod"], None).unwrap();
        }
        assert_eq!(resolver.evict_idle_for_budget(), 11);
        assert!(idle_weak.upgrade().is_none());
        assert!(held.ptr_eq(&resolver.resolve("held", ["env:prod"], None).unwrap()));
        assert_eq!(resolver.evict_idle_for_budget(), 0);
        drop(held);
        assert_eq!(resolver.evict_idle_for_budget(), 1);

        let mut resolver = ContextResolverBuilder::for_tests()
            .with_cached_contexts_limit(1)
            .build();
        let held = resolver.resolve("weak", ["env:prod"], None).unwrap();
        resolver.resolve("resident", ["env:prod"], None).unwrap();
        drop(held);
        assert_eq!(resolver.evict_idle_for_budget(), 1);
        let cache = resolver.context_cache.as_ref().unwrap();
        let shard = cache.state.shards[0].0.read().unwrap();
        assert!(shard.leaving.is_empty());
        assert!(shard.index.is_empty());
    }

    #[test]
    fn reuses_a_live_context_after_capacity_eviction() {
        let mut resolver = ContextResolverBuilder::for_tests()
            .with_cached_contexts_limit(1)
            .build();
        let held = resolver.resolve("metric.a", ["env:prod"], None).unwrap();
        resolver.resolve("metric.b", ["env:prod"], None).unwrap();

        let cache = resolver.context_cache.as_ref().unwrap();
        let key = cache_key(&held);
        assert!(cache.state.shards[0]
            .0
            .read()
            .unwrap()
            .get(key, index_hash(key))
            .is_none());
        assert_eq!(held.inner.strong_count(), 1);

        let resolved = resolver.resolve("metric.a", ["env:prod"], None).unwrap();
        assert!(held.ptr_eq(&resolved));
    }

    #[test]
    fn reuses_a_live_context_after_idle_expiration() {
        let mut resolver = ContextResolverBuilder::for_tests()
            .with_cached_contexts_limit(1)
            .build();
        let held = resolver.resolve("metric.a", ["env:prod"], None).unwrap();
        let cache = resolver.context_cache.as_ref().unwrap();
        {
            let mut shard = cache.state.shards[0].0.write().unwrap();
            let last_seen = shard.resident[0].last_seen.load(Relaxed);
            let cutoff = expiration_cutoff(last_seen + 21, Duration::from_secs(20));
            assert_eq!(shard.sweep(cutoff), (1, 2));
            assert_eq!(shard.resident.capacity(), 0);
            assert_eq!(shard.index.len(), 1);
        }
        assert_eq!(held.inner.strong_count(), 1);

        let resolved = resolver.resolve("metric.a", ["env:prod"], None).unwrap();
        assert!(held.ptr_eq(&resolved));
    }

    #[test]
    fn misses_and_sweeps_reap_dead_weak_entries() {
        let mut resolver = ContextResolverBuilder::for_tests()
            .with_cached_contexts_limit(1)
            .build();
        let held: Vec<_> = (0..10)
            .map(|i| resolver.resolve(format!("metric.{i}"), ["env:prod"], None).unwrap())
            .collect();
        let cache = resolver.context_cache.as_ref().unwrap().clone();
        let shard = &cache.state.shards[0].0;
        assert_eq!(shard.read().unwrap().leaving.len(), 9);
        drop(held);

        resolver.resolve("new", std::iter::empty::<&str>(), None).unwrap();
        assert_eq!(shard.read().unwrap().leaving.len(), 7);

        let mut shard = shard.write().unwrap();
        assert_eq!(shard.sweep(None), (0, 7));
        assert_eq!(shard.leaving.capacity(), 0);
        assert_eq!(shard.index.len(), 1);
        assert!(get(&shard, "new").is_some());
    }

    #[test]
    fn concurrent_hits_and_misses_share_one_context_per_key() {
        for capacity in [1, usize::MAX] {
            concurrent_resolve(capacity);
        }
    }

    fn concurrent_resolve(capacity: usize) {
        const THREADS: usize = 8;
        let resolver = ContextResolverBuilder::for_tests()
            .with_cached_contexts_limit(capacity)
            .build();
        let barrier = Barrier::new(THREADS);
        let names: Vec<_> = (0..128).map(|i| format!("metric.{i}")).collect();

        thread::scope(|scope| {
            let workers: Vec<_> = (0..THREADS)
                .map(|_| {
                    let mut resolver = resolver.clone();
                    let names = &names;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        names
                            .iter()
                            .map(|name| resolver.resolve(name, ["env:prod"], None).unwrap())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut workers = workers.into_iter();
            let first = workers.next().unwrap().join().unwrap();
            for worker in workers {
                let others = worker.join().unwrap();
                assert!(first.iter().zip(&others).all(|(a, b)| a.ptr_eq(b)));
            }
        });
    }

    #[test]
    #[cfg(target_pointer_width = "64")]
    fn compact_context_cache_layout() {
        use std::mem::size_of;

        assert_eq!(size_of::<ContextCache>(), 16);
        assert_eq!(size_of::<ResidentSlot>(), 24);
        assert_eq!(size_of::<LeavingSlot>(), 16);
    }
}
