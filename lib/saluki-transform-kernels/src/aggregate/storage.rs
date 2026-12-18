//! Stores live aggregate metrics in dense, typed pages.
//!
//! # Design
//!
//! The hash table stores only a row location. The row holds the context used to check for a match.
//! Separate pages give small rows, such as gauges, space for only their own payload type.
//! The index can grow without moving the rows, but a lookup must follow the location to read the row.
//! Side stores save space in each row at the cost of extra lookups and unpacking for less common values and metadata.
//!
//! ```text
//! Context hash -> HashTable<u32> -> Slot -> Rows[kind] -> Pages<Row<M, T>>
//!                                                               |
//!                           MetadataStore <- metadata_id <- [Header | payload]
//!                                                                        |
//!                                      SideStore<MetricValues> <- overflow index
//! ```
//!
//! The diagram shows logical fields and references, not field offsets or Rust's physical field order.
//! The byte sizes describe the 64-bit Rust layout with a two-byte attachment. They do not define an ABI.
//!
//! | Row | Bytes | Inline payload |
//! | --- | ---: | --- |
//! | `GaugeRow` | 40 | Up to two scalar points |
//! | `CountRow` | 48 | Up to two scalar points and the last update time |
//! | `RateRow` | 56 | Up to two scalar points and their rate interval |
//! | `SetRow` | 56 | One set bucket |
//! | `HistogramRow` | 80 | One bucket with up to three weighted samples |
//! | `DistributionRow` | 88 | One sketch bucket with up to four bins |
//!
//! Each row includes a 16-byte `Header`. An inline set bucket can still own heap storage for its members.
//!
use std::{mem, num::NonZeroU64, time::Duration};

use ddsketch::DDSketch;
use hashbrown::HashTable;
use saluki_core::data_model::event::metric::{
    context::Context, Histogram, HistogramPoints, MetricMetadata, MetricOrigin, MetricValues, ScalarPoints, SetBucket,
    SetPoints, SketchPoints,
};
use stringtheory::MetaString;

use super::AggregateMetricType as Kind;

const PAGE_BYTES: usize = 32 * 1024;
// Leave room for the resource tracking allocator's pointer trailer.
const PAGE_DATA_BYTES: usize = PAGE_BYTES - mem::size_of::<usize>();
const SPARE_PAGES: usize = 2;
const FALLBACK: u16 = 1 << 15;
const WEIGHTS_VARY: u16 = 1 << 8;
const OWNED_METADATA: u32 = 1 << 31;
const SLOT_BITS: u32 = 29;
const SLOT_MASK: u32 = (1 << SLOT_BITS) - 1;

/// The current location of a row, not a stable ID.
///
/// ```text
/// bits  31 .. 29 | 28 ........................ 0
///       kind (3) | row number within kind (29)
/// ```
///
/// Swapping rows or removing a row can move another row. Storage updates the affected index entries before reuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Slot(u32);

impl Slot {
    /// Encodes a kind and a zero-based row number.
    ///
    /// # Panics
    ///
    /// Panics if the row number does not fit in 29 bits.
    pub(super) fn new(kind: Kind, index: usize) -> Self {
        let index = u32::try_from(index).expect("row number fits in the index");
        assert!(index <= SLOT_MASK, "row number fits in the index");
        Self((kind.index() as u32) << SLOT_BITS | index)
    }

    /// Returns the kind of the row.
    pub(super) const fn kind(self) -> Kind {
        Kind::ALL[(self.0 >> SLOT_BITS) as usize]
    }

    /// Returns the row number within its kind.
    pub(super) const fn index(self) -> usize {
        (self.0 & SLOT_MASK) as usize
    }
}

/// A dense row sequence backed by page-sized allocations.
///
/// ```text
/// pages -> [full] [full] ... [last, possibly partial]
/// spare -> [empty] [empty]    (up to SPARE_PAGES, most recent first on reuse)
/// ```
///
/// Only the last live page can contain unused row slots. The row number selects a page and its offset within that page.
/// On removal, the last row fills the gap. Storage repairs the index entry for any row that moves.
/// Empty pages move to `spare` until it reaches its limit. This retains some memory to avoid allocation during churn.
struct Pages<T> {
    pages: Vec<Vec<T>>,
    spare: Vec<Vec<T>>,
    len: usize,
}

impl<T> Default for Pages<T> {
    fn default() -> Self {
        Self {
            pages: Vec::new(),
            spare: Vec::new(),
            len: 0,
        }
    }
}

const fn rows_per_page(row_bytes: usize) -> usize {
    let rows = PAGE_DATA_BYTES / row_bytes;
    if rows == 0 {
        1
    } else {
        rows
    }
}

const fn backing_page_bytes(row_bytes: usize) -> usize {
    PAGE_BYTES + row_bytes.saturating_sub(PAGE_DATA_BYTES)
}

impl<T> Pages<T> {
    const ROWS: usize = rows_per_page(mem::size_of::<T>());

    fn get(&self, index: usize) -> &T {
        &self.pages[index / Self::ROWS][index % Self::ROWS]
    }

    fn get_mut(&mut self, index: usize) -> &mut T {
        &mut self.pages[index / Self::ROWS][index % Self::ROWS]
    }

    fn push(&mut self, value: T) {
        if self.len.is_multiple_of(Self::ROWS) {
            self.pages
                .push(self.spare.pop().unwrap_or_else(|| Vec::with_capacity(Self::ROWS)));
        }
        self.pages[self.len / Self::ROWS].push(value);
        self.len += 1;
    }

    // When the rows occupy different pages, the first row must precede the second.
    fn swap(&mut self, first: usize, second: usize) {
        let (first_page, first_row) = (first / Self::ROWS, first % Self::ROWS);
        let (second_page, second_row) = (second / Self::ROWS, second % Self::ROWS);
        if first_page == second_page {
            self.pages[first_page].swap(first_row, second_row);
        } else {
            let (before, after) = self.pages.split_at_mut(second_page);
            mem::swap(&mut before[first_page][first_row], &mut after[0][second_row]);
        }
    }

    fn swap_remove(&mut self, index: usize) -> T {
        let page = self.pages.last_mut().expect("a live row has a page");
        let last = page.pop().expect("a live page has rows");
        self.len -= 1;
        if page.is_empty() {
            let page = self.pages.pop().expect("the last page exists");
            if self.spare.len() < SPARE_PAGES {
                self.spare.push(page);
            }
        }
        if index == self.len {
            last
        } else {
            mem::replace(self.get_mut(index), last)
        }
    }
}

enum SideSlot<T> {
    Live(T),
    Free(Option<u32>),
}

/// Stores uncommon payloads without increasing the size of every row.
///
/// ```text
/// row -> slot i: Live(T)
/// free -> slot j: Free(next) -> slot k: Free(None)
/// ```
///
/// A row owns each live slot. Removing a value adds its slot to the head of the free list.
/// Insertion reuses the most recently freed slot before it grows the pages.
/// Slot numbers cannot change while a row owns one. The store keeps its peak page allocation until all slots are
/// free. Trimming then keeps only the allowed spare pages and clears the free list.
struct SideStore<T> {
    slots: Pages<SideSlot<T>>,
    free: Option<u32>,
    live: usize,
}

impl<T> Default for SideStore<T> {
    fn default() -> Self {
        Self {
            slots: Pages::default(),
            free: None,
            live: 0,
        }
    }
}

impl<T> SideStore<T> {
    fn insert(&mut self, value: T) -> u32 {
        self.live += 1;
        if let Some(index) = self.free {
            let SideSlot::Free(next) = mem::replace(self.slots.get_mut(index as usize), SideSlot::Live(value)) else {
                unreachable!("the free list contains only free slots");
            };
            self.free = next;
            index
        } else {
            let index = u32::try_from(self.slots.len).expect("side slot number fits in the index");
            self.slots.push(SideSlot::Live(value));
            index
        }
    }

    fn get_mut(&mut self, index: u32) -> &mut T {
        match self.slots.get_mut(index as usize) {
            SideSlot::Live(value) => value,
            SideSlot::Free(_) => unreachable!("a retained row owns its side slot"),
        }
    }

    fn remove(&mut self, index: u32) -> T {
        let SideSlot::Live(value) = mem::replace(self.slots.get_mut(index as usize), SideSlot::Free(self.free)) else {
            unreachable!("a retained row owns its side slot");
        };
        self.free = Some(index);
        self.live -= 1;
        value
    }

    fn trim_if_empty(&mut self) {
        if self.live == 0 && self.slots.len != 0 {
            while self.slots.spare.len() < SPARE_PAGES {
                let Some(mut page) = self.slots.pages.pop() else { break };
                page.clear();
                self.slots.spare.push(page);
            }
            self.slots.pages.clear();
            self.slots.len = 0;
            self.free = None;
        }
    }
}

/// Stores uncommon metadata and encodes common origin and unit combinations in the row.
///
/// ```text
/// metadata_id   bit 31 | bits 30 ........................ 0
///                    1 | owned metadata slot
///                    0 | origin detail (30..3) | ms (2) | origin code (1..0)
/// ```
///
/// Inline origin codes represent no origin, DogStatsD, or an origin with product 10 and subproduct 11.
/// The first origin and the first non-empty unit stay with the context until removal, even if its kind changes.
/// An update can fill an empty unit but cannot change the origin or overwrite a unit.
/// A flush removes a non-counter when no open values remain. An idle counter can keep its metadata until expiry.
#[derive(Default)]
struct MetadataStore(SideStore<MetricMetadata>);

impl MetadataStore {
    fn insert(&mut self, metadata: MetricMetadata) -> u32 {
        if let Some(id) = static_metadata_id(&metadata) {
            id
        } else {
            let index = self.0.insert(metadata);
            assert!(index < OWNED_METADATA, "metadata slot fits in the index");
            OWNED_METADATA | index
        }
    }

    fn fill_unit(&mut self, id: &mut u32, unit: MetaString) {
        if unit.is_empty() {
            return;
        }
        if *id & OWNED_METADATA != 0 {
            let stored = self.0.get_mut(*id & !OWNED_METADATA);
            if stored.unit().is_none() {
                stored.set_unit(unit);
            }
        } else if *id & 4 == 0 {
            if unit == "millisecond" {
                *id |= 4;
            } else {
                *id = self.insert(static_metadata(*id).with_unit(unit));
            }
        }
    }

    fn clone_metadata(&self, id: u32) -> MetricMetadata {
        if id & OWNED_METADATA == 0 {
            static_metadata(id)
        } else {
            match self.0.slots.get((id & !OWNED_METADATA) as usize) {
                SideSlot::Live(metadata) => metadata.clone(),
                SideSlot::Free(_) => unreachable!("a retained row owns its metadata"),
            }
        }
    }

    fn remove(&mut self, id: u32) {
        if id & OWNED_METADATA != 0 {
            drop(self.0.remove(id & !OWNED_METADATA));
        }
    }
}

fn static_metadata_id(metadata: &MetricMetadata) -> Option<u32> {
    let unit = match metadata.unit() {
        None => 0,
        Some("millisecond") => 4,
        _ => return None,
    };
    let origin = match metadata.origin() {
        None => 0,
        Some(MetricOrigin::OriginMetadata {
            product: 10,
            subproduct: 10,
            product_detail: 0,
        }) => 1,
        Some(MetricOrigin::OriginMetadata {
            product: 10,
            subproduct: 11,
            product_detail,
        }) if *product_detail < (OWNED_METADATA >> 3) => (*product_detail << 3) | 2,
        _ => return None,
    };
    Some(origin | unit)
}

fn static_metadata(id: u32) -> MetricMetadata {
    let origin = match id & 3 {
        0 => None,
        1 => Some(MetricOrigin::dogstatsd()),
        _ => Some(MetricOrigin::OriginMetadata {
            product: 10,
            subproduct: 11,
            product_detail: id >> 3,
        }),
    };
    let unit = if id & 4 == 0 {
        MetaString::empty()
    } else {
        MetaString::from_static("millisecond")
    };
    MetricMetadata::default().with_origin(origin).with_unit(unit)
}

/// The common part of every typed row.
///
/// `attachment` is caller-owned state, separate from the metric's origin metadata.
/// `flags` selects how to read the payload:
///
/// ```text
/// flags & FALLBACK != 0 -> timestamp field stores an index into overflow
/// flags & FALLBACK == 0 -> payload is inline; flags count or describe its contents
/// ```
///
/// Inline `flags == 0` means empty. For histograms and sketches, the count is encoded plus one.
/// The histogram also uses a flag bit to distinguish per-sample weights from one shared weight.
pub(super) struct Header<M> {
    /// Retained context used for index lookups.
    pub(super) context: Context,
    metadata_id: u32,
    /// State supplied on context admission.
    pub(super) attachment: M,
    flags: u16,
}

/// A common header paired with the payload for one metric kind.
struct Row<M, T> {
    header: Header<M>,
    payload: T,
}

/// Up to two scalar points in timestamp order.
///
/// A singleton update replaces a gauge at the same timestamp. Counters and rates add to the existing point.
/// If a point cannot fit inline, storage merges the full values and tries to pack the result again.
#[derive(Default)]
struct Scalar {
    values: [f64; 2],
    timestamps: [u32; 2],
}

impl Scalar {
    fn pack(&mut self, points: &ScalarPoints, epoch: u64) -> Option<u16> {
        if points.len() > 2 {
            return None;
        }
        for (i, (timestamp, value)) in points.into_iter().enumerate() {
            self.timestamps[i] = encode_timestamp(epoch, timestamp)?;
            self.values[i] = value;
        }
        Some(points.len() as u16)
    }

    fn unpack(&self, len: u16, epoch: u64) -> ScalarPoints {
        (0..usize::from(len))
            .map(|i| (decode_timestamp(epoch, self.timestamps[i]), self.values[i]))
            .collect()
    }

    fn merge_single(&mut self, len: &mut u16, points: &ScalarPoints, epoch: u64, add: bool) -> bool {
        let Some((timestamp, value)) = points.single_point() else {
            return false;
        };
        let Some(timestamp) = encode_timestamp(epoch, timestamp) else {
            return false;
        };
        let n = usize::from(*len);
        if let Some(index) = self.timestamps[..n].iter().position(|&t| t == timestamp) {
            if add {
                self.values[index] += value;
            } else {
                self.values[index] = value;
            }
        } else if n < 2 {
            let index = usize::from(n == 1 && self.timestamps[0] < timestamp);
            if n == 1 && index == 0 {
                self.timestamps[1] = self.timestamps[0];
                self.values[1] = self.values[0];
            }
            self.timestamps[index] = timestamp;
            self.values[index] = value;
            *len += 1;
        } else {
            return false;
        }
        true
    }
}

/// Counter points and their last real update time for idle expiry.
///
/// Flush preserves `last_seen` when it adds zero values or repacks open buckets.
#[derive(Default)]
struct Count {
    scalar: Scalar,
    last_seen: u64,
}

/// Rate points and their common interval.
///
/// Inline addition requires matching intervals. Other updates use the general metric merge policy.
#[derive(Default)]
struct Rate {
    scalar: Scalar,
    interval: Duration,
}

#[derive(Default)]
struct Single<T> {
    value: T,
    timestamp: u32,
}

#[derive(Default)]
struct HistogramData {
    samples: [(f64, f64); 3],
    shared_weight: f64,
}

#[derive(Default)]
struct DistributionData {
    count: u64,
    summary: [f64; 4],
    counts: [u32; 4],
    keys: [i16; 4],
}

type GaugeRow<M> = Row<M, Scalar>;
type CountRow<M> = Row<M, Count>;
type RateRow<M> = Row<M, Rate>;
type SetRow<M> = Row<M, Single<SetBucket>>;
type HistogramRow<M> = Row<M, Single<HistogramData>>;
type DistributionRow<M> = Row<M, Single<DistributionData>>;

struct Rows<M> {
    gauge: Pages<GaugeRow<M>>,
    count: Pages<CountRow<M>>,
    rate: Pages<RateRow<M>>,
    set: Pages<SetRow<M>>,
    histogram: Pages<HistogramRow<M>>,
    distribution: Pages<DistributionRow<M>>,
}

impl<M> Default for Rows<M> {
    fn default() -> Self {
        Self {
            gauge: Pages::default(),
            count: Pages::default(),
            rate: Pages::default(),
            set: Pages::default(),
            histogram: Pages::default(),
            distribution: Pages::default(),
        }
    }
}

impl<M> Rows<M> {
    fn len(&self, kind: Kind) -> usize {
        match kind {
            Kind::Gauge => self.gauge.len,
            Kind::Counter => self.count.len,
            Kind::Rate => self.rate.len,
            Kind::Set => self.set.len,
            Kind::Histogram => self.histogram.len,
            Kind::Distribution => self.distribution.len,
        }
    }

    fn header(&self, slot: Slot) -> &Header<M> {
        let i = slot.index();
        match slot.kind() {
            Kind::Gauge => &self.gauge.get(i).header,
            Kind::Counter => &self.count.get(i).header,
            Kind::Rate => &self.rate.get(i).header,
            Kind::Set => &self.set.get(i).header,
            Kind::Histogram => &self.histogram.get(i).header,
            Kind::Distribution => &self.distribution.get(i).header,
        }
    }

    fn header_mut(&mut self, slot: Slot) -> &mut Header<M> {
        let i = slot.index();
        match slot.kind() {
            Kind::Gauge => &mut self.gauge.get_mut(i).header,
            Kind::Counter => &mut self.count.get_mut(i).header,
            Kind::Rate => &mut self.rate.get_mut(i).header,
            Kind::Set => &mut self.set.get_mut(i).header,
            Kind::Histogram => &mut self.histogram.get_mut(i).header,
            Kind::Distribution => &mut self.distribution.get_mut(i).header,
        }
    }

    fn push(&mut self, kind: Kind, header: Header<M>) {
        match kind {
            Kind::Gauge => self.gauge.push(Row {
                header,
                payload: Scalar::default(),
            }),
            Kind::Counter => self.count.push(Row {
                header,
                payload: Count::default(),
            }),
            Kind::Rate => self.rate.push(Row {
                header,
                payload: Rate::default(),
            }),
            Kind::Set => self.set.push(Row {
                header,
                payload: Single::default(),
            }),
            Kind::Histogram => self.histogram.push(Row {
                header,
                payload: Single::default(),
            }),
            Kind::Distribution => self.distribution.push(Row {
                header,
                payload: Single::default(),
            }),
        }
    }

    fn swap(&mut self, kind: Kind, first: usize, second: usize) {
        match kind {
            Kind::Gauge => self.gauge.swap(first, second),
            Kind::Counter => self.count.swap(first, second),
            Kind::Rate => self.rate.swap(first, second),
            Kind::Set => self.set.swap(first, second),
            Kind::Histogram => self.histogram.swap(first, second),
            Kind::Distribution => self.distribution.swap(first, second),
        }
    }

    fn swap_remove(&mut self, slot: Slot) -> Header<M> {
        let i = slot.index();
        match slot.kind() {
            Kind::Gauge => self.gauge.swap_remove(i).header,
            Kind::Counter => self.count.swap_remove(i).header,
            Kind::Rate => self.rate.swap_remove(i).header,
            Kind::Set => self.set.swap_remove(i).header,
            Kind::Histogram => self.histogram.swap_remove(i).header,
            Kind::Distribution => self.distribution.swap_remove(i).header,
        }
    }

    fn auxiliary(&mut self, slot: Slot) -> &mut u32 {
        let i = slot.index();
        match slot.kind() {
            Kind::Gauge => &mut self.gauge.get_mut(i).payload.timestamps[0],
            Kind::Counter => &mut self.count.get_mut(i).payload.scalar.timestamps[0],
            Kind::Rate => &mut self.rate.get_mut(i).payload.scalar.timestamps[0],
            Kind::Set => &mut self.set.get_mut(i).payload.timestamp,
            Kind::Histogram => &mut self.histogram.get_mut(i).payload.timestamp,
            Kind::Distribution => &mut self.distribution.get_mut(i).payload.timestamp,
        }
    }
}

/// Owns the rows, their context index, and the side stores.
pub(super) struct Storage<M> {
    rows: Rows<M>,
    index: HashTable<u32>,
    metadata: MetadataStore,
    overflow: SideStore<MetricValues>,
    // The first insertion fixes the epoch. Center the offset range on its arrival time when possible.
    epoch: Option<u64>,
}

impl<M> Default for Storage<M> {
    fn default() -> Self {
        Self {
            rows: Rows::default(),
            index: HashTable::new(),
            metadata: MetadataStore::default(),
            overflow: SideStore::default(),
            epoch: None,
        }
    }
}

impl<M> Storage<M> {
    /// Returns the largest row size, including the header and Rust layout padding.
    const fn max_row_bytes() -> usize {
        let sizes = [
            mem::size_of::<GaugeRow<M>>(),
            mem::size_of::<CountRow<M>>(),
            mem::size_of::<RateRow<M>>(),
            mem::size_of::<SetRow<M>>(),
            mem::size_of::<HistogramRow<M>>(),
            mem::size_of::<DistributionRow<M>>(),
        ];
        let mut largest = 0;
        let mut i = 0;
        while i < sizes.len() {
            if sizes[i] > largest {
                largest = sizes[i];
            }
            i += 1;
        }
        largest
    }

    /// Returns the per-row page cost at the lowest density among the row types.
    ///
    /// Charge full pages, including space for the tracking trailer and any remainder that cannot hold another row.
    pub(super) const fn paged_row_bytes() -> usize {
        let row_bytes = Self::max_row_bytes();
        backing_page_bytes(row_bytes).div_ceil(rows_per_page(row_bytes))
    }

    /// Estimates index backing bytes per row at growth.
    ///
    /// Each `hashbrown` bucket holds one index entry and one control byte. Large tables grow at a 7/8 load factor.
    /// Doubling the bucket count leaves the new table just under half full.
    /// This estimate excludes the trailing control group and the temporary overlap with the old table.
    pub(super) const fn index_entry_bytes() -> usize {
        (2 * Self::index_bucket_bytes() * 8).div_ceil(7)
    }

    const fn index_bucket_bytes() -> usize {
        mem::size_of::<u32>() + mem::size_of::<u8>()
    }

    /// Returns the fixed allowance for one partial page and the spare pages of each row kind.
    ///
    /// The estimate does not include the page directories, side stores, or heap allocations owned by rows.
    pub(super) const fn page_overhead_bytes() -> usize {
        backing_page_bytes(Self::max_row_bytes()) * Kind::ALL.len() * (1 + SPARE_PAGES)
    }

    /// Returns the number of retained contexts.
    pub(super) fn len(&self) -> usize {
        self.index.len()
    }

    /// Returns `true` if no contexts are retained.
    pub(super) fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Returns the row locations in dense order without borrowing storage after the call.
    pub(super) fn slots(&self) -> impl Iterator<Item = Slot> + use<M> {
        Kind::ALL
            .map(|kind| (kind, self.rows.len(kind)))
            .into_iter()
            .flat_map(|(kind, len)| (0..len).map(move |index| Slot::new(kind, index)))
    }

    /// Returns the number of retained rows of this kind.
    pub(super) fn len_for(&self, kind: Kind) -> usize {
        self.rows.len(kind)
    }

    /// Returns the number of live contexts with values in the overflow store.
    pub(super) fn overflow_contexts(&self) -> usize {
        self.overflow.live
    }

    /// Returns bytes in live and spare overflow value pages, excluding directories and owned heap allocations.
    pub(super) fn overflow_capacity_bytes(&self) -> usize {
        let slots = &self.overflow.slots;
        (slots.pages.len() + slots.spare.len()) * PAGE_BYTES
    }

    /// Returns the header at `slot`.
    pub(super) fn header(&self, slot: Slot) -> &Header<M> {
        self.rows.header(slot)
    }

    /// Reconstructs or clones the metric metadata at `slot`.
    pub(super) fn metadata(&self, slot: Slot) -> MetricMetadata {
        self.metadata.clone_metadata(self.header(slot).metadata_id)
    }

    /// Takes the metric metadata from a row about to be removed.
    pub(super) fn take_metadata(&mut self, slot: Slot) -> MetricMetadata {
        let id = mem::take(&mut self.rows.header_mut(slot).metadata_id);
        if id & OWNED_METADATA == 0 {
            static_metadata(id)
        } else {
            self.metadata.0.remove(id & !OWNED_METADATA)
        }
    }

    /// Finds the current location of `context`, if retained.
    #[inline]
    pub(super) fn find(&self, context: &Context) -> Option<Slot> {
        let key = context.key();
        self.index
            .find(key.as_u64(), |&slot| self.header(Slot(slot)).context.key() == key)
            .copied()
            .map(Slot)
    }

    /// Inserts a new context or updates an existing context in a single hash table probe.
    ///
    /// Returns `false` if inserting a new context would exceed `context_limit`.
    #[inline]
    pub(super) fn insert_or_update(
        &mut self, context: Context, values: MetricValues, metadata: MetricMetadata, last_seen: u64,
        context_limit: usize, on_new_context: impl FnOnce(&Context, Kind) -> M,
        on_type_change: impl FnOnce(&Context, Kind, Kind),
    ) -> bool {
        let key = context.key();
        let hash = key.as_u64();
        let current_len = self.index.len();
        let rows = &self.rows;
        match self.index.entry(
            hash,
            |&slot| rows.header(Slot(slot)).context.key() == key,
            |&slot| rows.header(Slot(slot)).context.key().as_u64(),
        ) {
            hashbrown::hash_table::Entry::Occupied(occupied) => {
                let slot = Slot(*occupied.get());
                let new_slot = self.update(slot, values, metadata, last_seen);
                if slot.kind() != new_slot.kind() {
                    on_type_change(&self.header(new_slot).context, slot.kind(), new_slot.kind());
                }
                true
            }
            hashbrown::hash_table::Entry::Vacant(vacant) => {
                if current_len >= context_limit {
                    return false;
                }
                let kind = Kind::from(&values);
                let slot = Slot::new(kind, self.rows.len(kind));
                let attachment = on_new_context(&context, kind);
                let metadata_id = self.metadata.insert(metadata);
                // Insert into the index using the already-found vacant bucket before borrowing `self` for `set_values`.
                vacant.insert(slot.0);
                self.rows.push(
                    kind,
                    Header {
                        context,
                        metadata_id,
                        attachment,
                        flags: 0,
                    },
                );
                self.epoch
                    .get_or_insert_with(|| last_seen.saturating_sub(u64::from(u32::MAX) / 2));
                self.set_values(slot, values, last_seen);
                true
            }
        }
    }

    /// Inserts a new context with its attachment.
    pub(super) fn insert(
        &mut self, context: Context, values: MetricValues, metadata: MetricMetadata, last_seen: u64, attachment: M,
    ) {
        let kind = Kind::from(&values);
        let slot = Slot::new(kind, self.rows.len(kind));
        let hash = context.key().as_u64();
        let metadata_id = self.metadata.insert(metadata);
        self.rows.push(
            kind,
            Header {
                context,
                metadata_id,
                attachment,
                flags: 0,
            },
        );
        self.epoch
            .get_or_insert_with(|| last_seen.saturating_sub(u64::from(u32::MAX) / 2));
        self.set_values(slot, values, last_seen);
        let rows = &self.rows;
        self.index
            .insert_unique(hash, slot.0, |&id| rows.header(Slot(id)).context.key().as_u64());
    }

    /// Merges an update and returns the row's location, which can change when the kind changes.
    ///
    /// A kind change keeps the context, attachment, and metadata but drops values of the old kind.
    pub(super) fn update(
        &mut self, slot: Slot, values: MetricValues, metadata: MetricMetadata, last_seen: u64,
    ) -> Slot {
        let kind = Kind::from(&values);
        let epoch = self.epoch.expect("a live row has an epoch");

        // Fast path for same-kind updates: performs a single page lookup, merges inline for scalars and small
        // histograms, and merges overflow rows directly in place without removing/reinserting the side-store slot.
        if slot.kind() == kind {
            let i = slot.index();
            match &values {
                MetricValues::Gauge(points) => {
                    let row = self.rows.gauge.get_mut(i);
                    if !metadata.unit.is_empty() {
                        self.metadata.fill_unit(&mut row.header.metadata_id, metadata.unit);
                    }
                    if row.header.flags & FALLBACK != 0 {
                        let aux = row.payload.timestamps[0];
                        self.overflow.get_mut(aux).merge(values);
                        return slot;
                    }
                    if row.payload.merge_single(&mut row.header.flags, points, epoch, false) {
                        return slot;
                    }
                    let mut old_values = self.take_values(slot);
                    old_values.merge(values);
                    self.set_values(slot, old_values, last_seen);
                    return slot;
                }
                MetricValues::Counter(points) => {
                    let row = self.rows.count.get_mut(i);
                    if !metadata.unit.is_empty() {
                        self.metadata.fill_unit(&mut row.header.metadata_id, metadata.unit);
                    }
                    row.payload.last_seen = last_seen;
                    if row.header.flags & FALLBACK != 0 {
                        let aux = row.payload.scalar.timestamps[0];
                        self.overflow.get_mut(aux).merge(values);
                        return slot;
                    }
                    if row
                        .payload
                        .scalar
                        .merge_single(&mut row.header.flags, points, epoch, true)
                    {
                        return slot;
                    }
                    let mut old_values = self.take_values(slot);
                    old_values.merge(values);
                    self.set_values(slot, old_values, last_seen);
                    return slot;
                }
                MetricValues::Rate(points, interval) => {
                    let row = self.rows.rate.get_mut(i);
                    if !metadata.unit.is_empty() {
                        self.metadata.fill_unit(&mut row.header.metadata_id, metadata.unit);
                    }
                    if row.header.flags & FALLBACK != 0 {
                        let aux = row.payload.scalar.timestamps[0];
                        self.overflow.get_mut(aux).merge(values);
                        return slot;
                    }
                    if row.payload.interval == *interval
                        && row
                            .payload
                            .scalar
                            .merge_single(&mut row.header.flags, points, epoch, true)
                    {
                        return slot;
                    }
                    let mut old_values = self.take_values(slot);
                    old_values.merge(values);
                    self.set_values(slot, old_values, last_seen);
                    return slot;
                }
                MetricValues::Histogram(points) => {
                    let row = self.rows.histogram.get_mut(i);
                    if !metadata.unit.is_empty() {
                        self.metadata.fill_unit(&mut row.header.metadata_id, metadata.unit);
                    }
                    if row.header.flags & FALLBACK != 0 {
                        let aux = row.payload.timestamp;
                        self.overflow.get_mut(aux).merge(values);
                        return slot;
                    }
                    // Inline single-bucket histogram merge when total sample count stays <= 3.
                    if row.header.flags != 0 && points.len() == 1 {
                        let (ts, incoming) = points.into_iter().next().expect("points.len() == 1");
                        let incoming_samples = incoming.samples();
                        let existing_count = usize::from((row.header.flags & 0xff) - 1);
                        if encode_timestamp(epoch, ts) == Some(row.payload.timestamp)
                            && existing_count + incoming_samples.len() <= 3
                        {
                            let mut weights_vary = row.header.flags & WEIGHTS_VARY != 0;
                            let (inc_weight, inc_varies) = incoming.weighting();
                            if !weights_vary {
                                if inc_varies {
                                    weights_vary = true;
                                } else if row.payload.value.shared_weight == 0.0 {
                                    row.payload.value.shared_weight = inc_weight;
                                } else if inc_weight != 0.0 && row.payload.value.shared_weight != inc_weight {
                                    weights_vary = true;
                                }
                            }
                            for (dst, sample) in row.payload.value.samples[existing_count..]
                                .iter_mut()
                                .zip(incoming_samples)
                            {
                                *dst = (sample.value.0, sample.weight.0);
                            }
                            let new_count = existing_count + incoming_samples.len();
                            row.header.flags = (new_count as u16 + 1) | if weights_vary { WEIGHTS_VARY } else { 0 };
                            return slot;
                        }
                    }
                    let mut old_values = self.take_values(slot);
                    old_values.merge(values);
                    self.set_values(slot, old_values, last_seen);
                    return slot;
                }
                MetricValues::Distribution(_) => {
                    let row = self.rows.distribution.get_mut(i);
                    if !metadata.unit.is_empty() {
                        self.metadata.fill_unit(&mut row.header.metadata_id, metadata.unit);
                    }
                    if row.header.flags & FALLBACK != 0 {
                        let aux = row.payload.timestamp;
                        self.overflow.get_mut(aux).merge(values);
                        return slot;
                    }
                    let mut old_values = self.take_values(slot);
                    old_values.merge(values);
                    self.set_values(slot, old_values, last_seen);
                    return slot;
                }
                MetricValues::Set(_) => {
                    let row = self.rows.set.get_mut(i);
                    if !metadata.unit.is_empty() {
                        self.metadata.fill_unit(&mut row.header.metadata_id, metadata.unit);
                    }
                    if row.header.flags & FALLBACK != 0 {
                        let aux = row.payload.timestamp;
                        self.overflow.get_mut(aux).merge(values);
                        return slot;
                    }
                    let mut old_values = self.take_values(slot);
                    old_values.merge(values);
                    self.set_values(slot, old_values, last_seen);
                    return slot;
                }
            }
        }

        if !metadata.unit.is_empty() {
            let header = self.rows.header_mut(slot);
            self.metadata.fill_unit(&mut header.metadata_id, metadata.unit);
        }
        self.discard_values(slot);
        let mut header = self.unlink(slot);
        header.flags = 0;
        let new_slot = Slot::new(kind, self.rows.len(kind));
        let hash = header.context.key().as_u64();
        self.rows.push(kind, header);
        self.set_values(new_slot, values, last_seen);
        let rows = &self.rows;
        self.index
            .insert_unique(hash, new_slot.0, |&id| rows.header(Slot(id)).context.key().as_u64());
        new_slot
    }

    /// Returns the last real update time for a counter, or zero for other kinds.
    pub(super) fn last_seen(&self, slot: Slot) -> u64 {
        if slot.kind() == Kind::Counter {
            self.rows.count.get(slot.index()).payload.last_seen
        } else {
            0
        }
    }

    /// Reads a packed singleton gauge without unpacking or modifying the row.
    pub(super) fn single_packed_gauge(&self, slot: Slot) -> Option<(u64, f64)> {
        if slot.kind() != Kind::Gauge {
            return None;
        }
        let row = self.rows.gauge.get(slot.index());
        if row.header.flags != 1 {
            return None;
        }
        let epoch = self.epoch.expect("a live row has an epoch");
        Some((epoch + u64::from(row.payload.timestamps[0]), row.payload.values[0]))
    }

    /// Reads a packed singleton counter `(timestamp, value, last_seen)` without unpacking or modifying the row.
    pub(super) fn single_packed_counter(&self, slot: Slot) -> Option<(u64, f64, u64)> {
        if slot.kind() != Kind::Counter {
            return None;
        }
        let row = self.rows.count.get(slot.index());
        if row.header.flags != 1 {
            return None;
        }
        let epoch = self.epoch.expect("a live row has an epoch");
        Some((
            epoch + u64::from(row.payload.scalar.timestamps[0]),
            row.payload.scalar.values[0],
            row.payload.last_seen,
        ))
    }

    /// Clears a retained packed counter's inline points in place without unpacking or repacking.
    pub(super) fn clear_packed_counter_values(&mut self, slot: Slot) {
        debug_assert!(slot.kind() == Kind::Counter);
        let row = self.rows.count.get_mut(slot.index());
        debug_assert!(row.header.flags & FALLBACK == 0);
        row.header.flags = 0;
    }

    /// Takes the values without removing the row or its metadata.
    ///
    /// This clears the flags and returns any overflow slot to the free list.
    /// Repack a retained row with `set_values`, or remove the row before processing another update.
    pub(super) fn take_values(&mut self, slot: Slot) -> MetricValues {
        let flags = mem::take(&mut self.rows.header_mut(slot).flags);
        if flags & FALLBACK != 0 {
            return self.overflow.remove(*self.rows.auxiliary(slot));
        }
        let i = slot.index();
        let epoch = self.epoch.expect("a live row has an epoch");
        match slot.kind() {
            Kind::Gauge => MetricValues::Gauge(self.rows.gauge.get(i).payload.unpack(flags, epoch)),
            Kind::Counter => MetricValues::Counter(self.rows.count.get(i).payload.scalar.unpack(flags, epoch)),
            Kind::Rate => {
                let rate = &self.rows.rate.get(i).payload;
                MetricValues::Rate(rate.scalar.unpack(flags, epoch), rate.interval)
            }
            Kind::Set => {
                let payload = &mut self.rows.set.get_mut(i).payload;
                let buckets = (flags != 0).then(|| {
                    (
                        decode_timestamp(epoch, payload.timestamp),
                        mem::take(&mut payload.value),
                    )
                });
                MetricValues::Set(SetPoints::from_buckets(buckets))
            }
            Kind::Histogram => {
                let payload = &self.rows.histogram.get(i).payload;
                let buckets = (flags != 0).then(|| {
                    let count = (flags & 0xff) - 1;
                    let histogram = Histogram::from_weighted_samples(
                        payload.value.samples[..usize::from(count)].iter().copied(),
                        payload.value.shared_weight,
                        flags & WEIGHTS_VARY != 0,
                    );
                    (decode_timestamp(epoch, payload.timestamp), histogram)
                });
                MetricValues::Histogram(buckets.into_iter().collect::<HistogramPoints>())
            }
            Kind::Distribution => {
                let payload = &self.rows.distribution.get(i).payload;
                let buckets = (flags != 0).then(|| {
                    let count = usize::from(flags - 1);
                    let data = &payload.value;
                    let [min, max, sum, avg] = data.summary;
                    let bins = data.keys[..count]
                        .iter()
                        .copied()
                        .zip(data.counts[..count].iter().copied());
                    let sketch = DDSketch::from_raw_parts(bins, data.count, min, max, sum, avg);
                    (decode_timestamp(epoch, payload.timestamp), sketch)
                });
                MetricValues::Distribution(buckets.into_iter().collect::<SketchPoints>())
            }
        }
    }

    /// Fills a new row or a row emptied by `take_values`.
    ///
    /// Pass values of the row's kind. A live overflow slot must already be released.
    /// When the values cannot fit inline, the row stores the index of a new overflow slot.
    pub(super) fn set_values(&mut self, slot: Slot, values: MetricValues, last_seen: u64) {
        let i = slot.index();
        let epoch = self.epoch.expect("a live row has an epoch");
        let flags = match &values {
            MetricValues::Gauge(points) => self.rows.gauge.get_mut(i).payload.pack(points, epoch),
            MetricValues::Counter(points) => {
                let payload = &mut self.rows.count.get_mut(i).payload;
                payload.last_seen = last_seen;
                payload.scalar.pack(points, epoch)
            }
            MetricValues::Rate(points, interval) => {
                let payload = &mut self.rows.rate.get_mut(i).payload;
                payload.interval = *interval;
                payload.scalar.pack(points, epoch)
            }
            MetricValues::Set(points) if points.len() == 1 => {
                // Borrowed iteration exposes the timestamp without cloning any member.
                if let Some(timestamp) = points
                    .into_iter()
                    .next()
                    .and_then(|(ts, _)| encode_timestamp(epoch, ts))
                {
                    let MetricValues::Set(points) = values else {
                        unreachable!()
                    };
                    let (_, value) = points.into_buckets().next().expect("there is one Set bucket");
                    let row = self.rows.set.get_mut(i);
                    row.payload = Single { value, timestamp };
                    row.header.flags = 1;
                    return;
                }
                None
            }
            MetricValues::Histogram(points) if points.len() == 1 => {
                let (timestamp, histogram) = points.into_iter().next().expect("there is one histogram bucket");
                let samples = histogram.samples();
                if let Some(timestamp) = encode_timestamp(epoch, timestamp).filter(|_| samples.len() <= 3) {
                    let payload = &mut self.rows.histogram.get_mut(i).payload;
                    payload.timestamp = timestamp;
                    let (shared_weight, weights_vary) = histogram.weighting();
                    payload.value.shared_weight = shared_weight;
                    for (dest, sample) in payload.value.samples.iter_mut().zip(samples) {
                        *dest = (sample.value.0, sample.weight.0);
                    }
                    Some((samples.len() as u16 + 1) | if weights_vary { WEIGHTS_VARY } else { 0 })
                } else {
                    None
                }
            }
            MetricValues::Distribution(points) if points.len() == 1 => {
                let (timestamp, sketch) = points.into_iter().next().expect("there is one sketch bucket");
                if let Some(timestamp) = encode_timestamp(epoch, timestamp).filter(|_| sketch.bin_count() <= 4) {
                    let payload = &mut self.rows.distribution.get_mut(i).payload;
                    payload.timestamp = timestamp;
                    payload.value.count = sketch.count();
                    payload.value.summary = [
                        sketch.stored_min(),
                        sketch.stored_max(),
                        sketch.stored_sum(),
                        sketch.stored_avg(),
                    ];
                    for (j, bin) in sketch.bins().iter().enumerate() {
                        payload.value.keys[j] = bin.key() as i16;
                        payload.value.counts[j] = bin.count();
                    }
                    Some(sketch.bin_count() as u16 + 1)
                } else {
                    None
                }
            }
            _ if values.is_empty() => Some(0),
            _ => None,
        };
        self.rows.header_mut(slot).flags = if let Some(flags) = flags {
            flags
        } else {
            *self.rows.auxiliary(slot) = self.overflow.insert(values);
            FALLBACK
        };
    }

    fn discard_values(&mut self, slot: Slot) {
        if self.header(slot).flags & FALLBACK != 0 {
            self.overflow.remove(*self.rows.auxiliary(slot));
        }
    }

    /// Removes a row and returns its header with the caller-owned attachment.
    pub(super) fn remove(&mut self, slot: Slot) -> Header<M> {
        self.discard_values(slot);
        let header = self.unlink(slot);
        self.metadata.remove(header.metadata_id);
        header
    }

    // Remove the index entry before moving the last row into its place. Repair the moved row's entry by old slot.
    fn unlink(&mut self, slot: Slot) -> Header<M> {
        let hash = self.header(slot).context.key().as_u64();
        self.index
            .find_entry(hash, |&id| id == slot.0)
            .expect("a live row is indexed")
            .remove();
        let header = self.rows.swap_remove(slot);
        let len = self.rows.len(slot.kind());
        if slot.index() < len {
            let from = Slot::new(slot.kind(), len);
            let hash = self.header(slot).context.key().as_u64();
            *self
                .index
                .find_mut(hash, |&id| id == from.0)
                .expect("a moved row is indexed") = slot.0;
        }
        header
    }

    /// Exchanges two live rows of one kind and updates both index entries.
    ///
    /// Pass the earlier position first so the backing pages can borrow both rows at once.
    pub(super) fn swap(&mut self, first: Slot, second: Slot) {
        debug_assert!(first.kind() == second.kind() && first.index() < second.index());
        let slots = [first, second];
        let hashes = slots.map(|slot| self.header(slot).context.key().as_u64());
        let entries = self.index.get_disjoint_mut(hashes, |i, &id| id == slots[i].0);
        let [Some(first_entry), Some(second_entry)] = entries else {
            unreachable!("both live rows are indexed");
        };
        mem::swap(first_entry, second_entry);
        self.rows.swap(first.kind(), first.index(), second.index());
    }

    /// Trims empty side stores. The index keeps its allocation for reuse even after all rows expire.
    pub(super) fn trim_empty_side_stores(&mut self) {
        self.metadata.0.trim_if_empty();
        self.overflow.trim_if_empty();
    }
}

/// Encodes a nonzero timestamp as an unsigned offset from the storage epoch.
///
/// Missing timestamps and values outside the offset range require overflow storage.
/// Offset zero means the epoch itself, not a missing timestamp. A zero epoch cannot encode a real time at offset zero.
fn encode_timestamp(epoch: u64, timestamp: Option<NonZeroU64>) -> Option<u32> {
    u32::try_from(timestamp?.get().checked_sub(epoch)?).ok()
}

// Only decode an occupied timestamp field. Flags distinguish empty and overflow rows from inline offsets.
fn decode_timestamp(epoch: u64, timestamp: u32) -> Option<NonZeroU64> {
    NonZeroU64::new(epoch + u64::from(timestamp))
}

#[cfg(test)]
mod tests {
    use saluki_core::data_model::{event::metric::SampleRate, tags::TagSet};

    use super::*;

    #[test]
    fn row_sizes() {
        assert_eq!(mem::size_of::<Header<u16>>(), 16);
        assert_eq!(mem::size_of::<GaugeRow<u16>>(), 40);
        assert_eq!(mem::size_of::<CountRow<u16>>(), 48);
        assert_eq!(mem::size_of::<RateRow<u16>>(), 56);
        assert_eq!(mem::size_of::<SetRow<u16>>(), 56);
        assert_eq!(mem::size_of::<HistogramRow<u16>>(), 80);
        assert_eq!(mem::size_of::<DistributionRow<u16>>(), 88);
    }

    #[test]
    fn every_type_matches_metric_values_merge() {
        let context = Context::from_static_name("dense.roundtrip");
        let different = Context::from_static_name("dense.swap.tail");
        let first_metadata = MetricMetadata::default().with_origin(MetricOrigin::dogstatsd());
        let new_metadata = MetricMetadata::default()
            .with_source_type(Some("generic".into()))
            .with_unit("bytes");
        let mut storage = Storage::default();
        let mut histogram = Histogram::default();
        histogram.insert(-8.0, SampleRate::unsampled());
        histogram.insert(8.0, SampleRate::try_from(0.25).unwrap());
        let histogram = HistogramPoints::from_iter([(NonZeroU64::new(10), histogram)]);
        let rate = Duration::new(10, 17);
        let cases = [
            (MetricValues::gauge((10, 4.0)), MetricValues::gauge((10, 5.0))),
            (MetricValues::counter((10, -0.0)), MetricValues::counter((20, 2.0))),
            (MetricValues::rate((10, 6.0), rate), MetricValues::rate((10, 7.0), rate)),
            (
                MetricValues::rate((10, 6.0), rate),
                MetricValues::rate((11, 2.0), Duration::new(10, 18)),
            ),
            (MetricValues::set((10, "a")), MetricValues::set((10, ["a", "b"]))),
            (MetricValues::histogram(histogram), MetricValues::histogram((10, 3.0))),
            (
                MetricValues::distribution((10, [2.0, 3.0])),
                MetricValues::distribution((10, 5.0)),
            ),
        ];
        storage.insert(context.clone(), cases[0].0.clone(), first_metadata.clone(), 10, 0u16);
        storage.insert(
            different.clone(),
            MetricValues::gauge((10, 42.0)),
            MetricMetadata::default(),
            10,
            0u16,
        );
        for (before, incoming) in cases {
            let mut expected = before.clone();
            expected.merge(incoming.clone());
            let slot = storage.find(&context).unwrap();
            drop(storage.take_values(slot));
            storage.update(slot, before, new_metadata.clone(), 10);
            let slot = storage.find(&context).unwrap();
            storage.update(slot, incoming, MetricMetadata::default().with_unit("ignored"), 20);
            assert_eq!(storage.find(&context), Some(slot));
            assert_eq!(storage.take_values(slot), expected);
            assert_eq!(storage.metadata(slot), first_metadata.clone().with_unit("bytes"));
            assert_eq!(storage.len(), 2);
        }
        let tail = storage.find(&different).unwrap();
        assert_eq!(storage.take_values(tail), MetricValues::gauge((10, 42.0)));
    }

    fn assert_spill_matches_merge(mut before: MetricValues, incoming: MetricValues) {
        let kind = Kind::from(&incoming);
        let context = Context::from_static_name("dense.spill");
        let mut storage = Storage::default();
        storage.insert(context.clone(), before.clone(), MetricMetadata::default(), 10, ());
        let slot = storage.find(&context).unwrap();
        before.merge(incoming.clone());

        assert_eq!(storage.overflow_contexts(), 0, "{kind:?} starts inline");
        let slot = storage.update(slot, incoming, MetricMetadata::default(), 30);
        assert_eq!(storage.overflow_contexts(), 1, "{kind:?} spills on update");
        assert_eq!(storage.find(&context), Some(slot));
        assert_eq!(slot.kind(), kind);
        assert_eq!(storage.take_values(slot), before);
    }

    #[test]
    fn scalar_third_timestamp_spills_after_merge() {
        let before = [(10, 1.0), (20, 2.0)];
        let incoming = (30, 3.0);
        let interval = Duration::from_secs(10);
        for (before, incoming) in [
            (MetricValues::gauge(before), MetricValues::gauge(incoming)),
            (MetricValues::counter(before), MetricValues::counter(incoming)),
            (
                MetricValues::rate(before, interval),
                MetricValues::rate(incoming, interval),
            ),
        ] {
            assert_spill_matches_merge(before, incoming);
        }
    }

    #[test]
    fn set_second_bucket_spills_after_merge() {
        assert_spill_matches_merge(MetricValues::set((10, ["a", "b"])), MetricValues::set((20, "c")));
    }

    #[test]
    fn histogram_fourth_sample_spills_after_merge() {
        assert_spill_matches_merge(
            MetricValues::histogram((10, [1.0, 2.0, 3.0])),
            MetricValues::histogram((10, 4.0)),
        );
    }

    #[test]
    fn histogram_second_bucket_spills_after_merge() {
        assert_spill_matches_merge(MetricValues::histogram((10, 1.0)), MetricValues::histogram((20, 2.0)));
    }

    fn distribution_bins(values: &MetricValues) -> usize {
        let MetricValues::Distribution(points) = values else {
            panic!("expected a distribution")
        };
        assert_eq!(points.len(), 1);
        points.into_iter().next().unwrap().1.bin_count()
    }

    #[test]
    fn distribution_fifth_bin_spills_after_merge() {
        let before = MetricValues::distribution((10, [1.0, 2.0, 4.0, 8.0]));
        let incoming = MetricValues::distribution((10, 16.0));
        assert_eq!(distribution_bins(&before), 4);
        let mut merged = before.clone();
        merged.merge(incoming.clone());
        assert_eq!(distribution_bins(&merged), 5);
        assert_spill_matches_merge(before, incoming);
    }

    #[test]
    fn distribution_second_bucket_spills_after_merge() {
        assert_spill_matches_merge(
            MetricValues::distribution((10, 1.0)),
            MetricValues::distribution((20, 2.0)),
        );
    }

    #[test]
    fn kind_change_spills_after_merge() {
        let incoming = MetricValues::distribution((10, [1.0, 2.0, 4.0, 8.0, 16.0]));
        assert_eq!(distribution_bins(&incoming), 5);
        assert_spill_matches_merge(MetricValues::gauge((10, 1.0)), incoming);
    }

    #[test]
    fn an_oversized_attachment_still_leaves_one_row_per_page() {
        type Attachment = [u8; PAGE_BYTES];
        assert_eq!(Pages::<GaugeRow<Attachment>>::ROWS, 1);
        assert!(Storage::<Attachment>::paged_row_bytes() > PAGE_BYTES);
    }

    #[test]
    fn overflow_preserves_wide_timestamps_and_overlapping_buckets() {
        let mut storage = Storage::default();
        let context = Context::from_static_name("dense.overflow");
        let values = MetricValues::gauge([(1, 1.0), (2, 2.0), (3, 3.0), (u64::MAX, 4.0)]);
        storage.insert(
            context.clone(),
            values.clone(),
            MetricMetadata::default(),
            u64::MAX - 5,
            0u16,
        );
        let slot = storage.find(&context).unwrap();
        assert_eq!(storage.overflow.live, 1);
        let incoming = MetricValues::gauge((u64::MAX, 7.0));
        storage.update(slot, incoming, MetricMetadata::default(), u64::MAX);
        assert_eq!(storage.overflow.live, 1);
        let mut actual = storage.take_values(slot);
        assert_eq!(
            actual.split_at_timestamp(u64::MAX - 1),
            Some(MetricValues::gauge([(1, 1.0), (2, 2.0), (3, 3.0)]))
        );
        assert_eq!(actual, MetricValues::gauge((u64::MAX, 7.0)));
        storage.set_values(slot, actual, u64::MAX);
        assert_eq!(storage.overflow.live, 0);
        assert_eq!(storage.take_values(slot), MetricValues::gauge((u64::MAX, 7.0)));
    }

    #[test]
    fn warm_churn_reuses_empty_pages_and_the_thin_index() {
        let mut storage = Storage::default();
        let rows_per_page = Pages::<GaugeRow<u16>>::ROWS;
        let contexts = (0..5 * rows_per_page)
            .map(|i| Context::from_parts(format!("dense.churn.{i}"), TagSet::default()))
            .collect::<Vec<_>>();
        let insert = |storage: &mut Storage<u16>, context: &Context| {
            storage.insert(
                context.clone(),
                MetricValues::gauge((10, 1.0)),
                MetricMetadata::default(),
                10,
                0u16,
            );
        };
        for context in &contexts {
            insert(&mut storage, context);
        }
        let index_bytes = storage.index.allocation_size();
        for context in &contexts[1..] {
            let slot = storage.find(context).unwrap();
            assert_eq!(storage.remove(slot).context, *context);
        }
        assert_eq!(storage.len(), 1);
        assert_eq!(storage.rows.gauge.pages.len(), 1);
        assert_eq!(storage.rows.gauge.spare.len(), SPARE_PAGES);
        assert!(storage.index.allocation_size() <= index_bytes);
        let spare = storage.rows.gauge.spare.last().unwrap().as_ptr();
        for context in &contexts[1..] {
            insert(&mut storage, context);
        }
        assert_eq!(storage.len(), contexts.len());
        assert_eq!(storage.rows.gauge.pages[1].as_ptr(), spare);
        assert_eq!(storage.index.allocation_size(), index_bytes);
        for context in &contexts {
            assert_eq!(&storage.header(storage.find(context).unwrap()).context, context);
        }
    }

    #[test]
    fn inline_histogram_weighted_merges_and_spill_match_reference_merge() {
        let context = Context::from_static_name("hist.weighted");
        let make_hist = |samples: &[(f64, f64)]| {
            let mut h = Histogram::default();
            for &(v, rate) in samples {
                h.insert(v, SampleRate::try_from(rate).unwrap());
            }
            MetricValues::histogram(HistogramPoints::from_iter([(NonZeroU64::new(10), h)]))
        };

        // Sequence: empty -> uniform 0.5 -> same 0.5 (2 inline) -> varying 0.25 (3 inline, WEIGHTS_VARY) ->
        // 4th sample (spills to overflow) -> 5th sample (in-place overflow merge).
        let sequence = [
            make_hist(&[]),
            make_hist(&[(10.0, 0.5)]),
            make_hist(&[(20.0, 0.5)]),
            make_hist(&[(30.0, 0.25)]),
            make_hist(&[(40.0, 1.0)]),
            make_hist(&[(50.0, 0.5)]),
        ];

        let mut storage = Storage::<()>::default();
        let mut expected = sequence[0].clone();
        storage.insert(context.clone(), sequence[0].clone(), MetricMetadata::default(), 10, ());

        for (step, incoming) in sequence.iter().enumerate().skip(1) {
            expected.merge(incoming.clone());
            let slot = storage.find(&context).unwrap();
            storage.update(slot, incoming.clone(), MetricMetadata::default(), 10 + step as u64);
            assert_eq!(
                storage.overflow_contexts(),
                usize::from(step >= 4),
                "unexpected overflow state at step {step}"
            );
            let snapshot = storage.take_values(slot);
            assert_eq!(snapshot, expected, "mismatch at step {step}");
            storage.set_values(slot, snapshot, 10 + step as u64);
        }
    }

    #[test]
    fn in_place_overflow_merge_matches_reference_and_advances_counter_last_seen() {
        let interval = Duration::from_secs(10);
        let cases = [
            (
                "gauge",
                MetricValues::gauge([(10, 1.0), (20, 2.0), (30, 3.0)]),
                MetricValues::gauge((40, 4.0)),
            ),
            (
                "counter",
                MetricValues::counter([(10, 1.0), (20, 2.0), (30, 3.0)]),
                MetricValues::counter((30, 5.0)),
            ),
            (
                "rate_same_interval",
                MetricValues::rate([(10, 1.0), (20, 2.0), (30, 3.0)], interval),
                MetricValues::rate((20, 4.0), interval),
            ),
            (
                "rate_diff_interval",
                MetricValues::rate([(10, 1.0), (20, 2.0), (30, 3.0)], interval),
                MetricValues::rate((40, 9.0), Duration::from_secs(20)),
            ),
            (
                "set",
                MetricValues::set([(10, "a"), (20, "b")]),
                MetricValues::set((20, "c")),
            ),
            (
                "distribution",
                MetricValues::distribution((10, [1.0, 2.0, 4.0, 8.0, 16.0])),
                MetricValues::distribution((10, 32.0)),
            ),
        ];

        for (label, initial, incoming) in cases {
            let ctx = Context::from_parts(format!("overflow.{label}"), TagSet::default());
            let mut storage = Storage::<()>::default();
            storage.insert(ctx.clone(), initial.clone(), MetricMetadata::default(), 100, ());
            assert_eq!(storage.overflow_contexts(), 1, "{label} should start in overflow");

            let slot = storage.find(&ctx).unwrap();
            storage.update(slot, incoming.clone(), MetricMetadata::default(), 250);
            assert_eq!(storage.overflow_contexts(), 1, "{label} remains in overflow");
            if label == "counter" {
                assert_eq!(
                    storage.last_seen(slot),
                    250,
                    "counter last_seen must advance on overflow update"
                );
            }

            let mut expected = initial;
            expected.merge(incoming);
            assert_eq!(storage.take_values(slot), expected, "{label} merged values mismatch");
        }
    }
}
