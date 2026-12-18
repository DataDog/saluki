//! Sharing-optimized strings and string interning utilities.
//!
//! `stringtheory` provides two main components: a sharing-optimized string type, `MetaString`, and string interning
//! implementations (`FixedSizeInterner`, `GenericMapInterner`, etc). These components are meant to work in concert,
//! allowing for using a single string type that can handle owned, shared, and interned strings, and providing a way to
//! efficiently intern strings when possible.
#![deny(warnings)]
#![expect(
    clippy::enum_clike_unportable_variant,
    reason = "the tag values fit in one byte of a `usize` on supported platforms"
)]

use std::{
    borrow::{Borrow, Cow},
    fmt, hash,
    mem::ManuallyDrop,
    ops::Deref,
    ptr::NonNull,
    slice::from_raw_parts,
    str::from_utf8_unchecked,
    sync::Arc,
};

use serde::{Deserialize, Serialize};

mod clone;

pub use self::clone::CheapMetaString;

pub mod interning;
use self::interning::{InternedString, InternedStringState, Interner};

const ZERO_VALUE: usize = 0;
const TOP_MOST_BIT: usize = usize::MAX & !(isize::MAX as usize);
const INLINED_STR_DATA_BUF_LEN: usize = std::mem::size_of::<usize>() * 3;
// MetaString stores its discriminant in the top byte of the third machine word, which lands at a different byte
// offset in memory depending on endianness.
const TOP_BYTE_INDEX: usize = if cfg!(target_endian = "little") {
    std::mem::size_of::<usize>() - 1
} else {
    0
};
const INLINED_STR_TAG_INDEX: usize = std::mem::size_of::<usize>() * 2 + TOP_BYTE_INDEX;
const INLINED_STR_MAX_LEN: usize = INLINED_STR_TAG_INDEX;
const INLINED_STR_MAX_LEN_U8: u8 = INLINED_STR_MAX_LEN as u8;

const UNION_TYPE_TAG_VALUE_STATIC: u8 = get_offset_tag_value(0);
const UNION_TYPE_TAG_VALUE_INTERNED_FIXED_SIZE: u8 = get_offset_tag_value(1);
const UNION_TYPE_TAG_VALUE_INTERNED_GENERIC_MAP: u8 = get_offset_tag_value(2);
const UNION_TYPE_TAG_VALUE_SHARED: u8 = get_offset_tag_value(3);

const fn get_offset_tag_value(tag: u8) -> u8 {
    const UNION_TYPE_TAG_VALUE_BASE: u8 = INLINED_STR_MAX_LEN as u8 + 1;

    if tag > (u8::MAX - INLINED_STR_MAX_LEN as u8) {
        panic!("Union type tag value must fit in the discriminant byte.");
    }

    tag + UNION_TYPE_TAG_VALUE_BASE
}

const fn get_scaled_union_tag(tag: u8) -> usize {
    // We want to shift our tag value (single byte) to make it the top most byte in a `usize`.
    const UNION_TYPE_TAG_VALUE_SHIFT: u32 = (std::mem::size_of::<usize>() as u32 - 1) * 8;

    (tag as usize) << UNION_TYPE_TAG_VALUE_SHIFT
}

// High-level invariant checks to ensure `stringtheory` isn't being used on an unsupported platform.
#[cfg(not(target_pointer_width = "64"))]
const _INVARIANTS_CHECK: () = {
    compile_error!("`stringtheory` is only supported on 64-bit platforms.");
};

const fn is_tagged(cap: u8) -> bool {
    cap & 0b10000000 != 0
}

const fn tag_cap(cap: usize) -> usize {
    cap | TOP_MOST_BIT
}

const fn untag_cap(cap: usize) -> usize {
    cap & !(TOP_MOST_BIT)
}

#[derive(Clone, Copy, Eq, PartialEq)]
#[repr(usize)]
enum Zero {
    Zero = ZERO_VALUE,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(usize)]
enum Tag {
    Static = get_scaled_union_tag(UNION_TYPE_TAG_VALUE_STATIC),
    InternedFixedSize = get_scaled_union_tag(UNION_TYPE_TAG_VALUE_INTERNED_FIXED_SIZE),
    InternedGenericMap = get_scaled_union_tag(UNION_TYPE_TAG_VALUE_INTERNED_GENERIC_MAP),
    Shared = get_scaled_union_tag(UNION_TYPE_TAG_VALUE_SHARED),
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EmptyUnion {
    ptr: Zero, // Field one.
    len: Zero, // Field two.
    cap: Zero, // Field three.
}

impl EmptyUnion {
    const fn new() -> Self {
        Self {
            ptr: Zero::Zero,
            len: Zero::Zero,
            cap: Zero::Zero,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct OwnedUnion {
    ptr: *mut u8, // Field one
    len: usize,   // Field two.
    cap: usize,   // Field three.
}

impl OwnedUnion {
    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: We know our pointer is valid, and non-null, since it's derived from a valid `String`, and that the
        // data it points to is valid UTF-8, again, by virtue of it being derived from a valid `String`.
        unsafe { from_utf8_unchecked(from_raw_parts(self.ptr, self.len)) }
    }

    fn into_owned(self) -> String {
        // SAFETY: We know our pointer is valid, and non-null, since it's derived from a valid `String`, and that the
        // data it points to is valid UTF-8, again, by virtue of it being derived from a valid `String`.
        unsafe { String::from_raw_parts(self.ptr, self.len, untag_cap(self.cap)) }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct StaticUnion {
    value: &'static str, // Fields one and two.
    _cap: Tag,           // Field three.
}

impl StaticUnion {
    #[inline]
    const fn as_str(&self) -> &str {
        self.value
    }
}

#[repr(C)]
struct InternedUnion {
    state: InternedStateUnion, // Fields one and two.
    _cap: Tag,                 // Field three.
}

impl Drop for InternedUnion {
    fn drop(&mut self) {
        match self._cap {
            Tag::InternedFixedSize => {
                // SAFETY: `_cap` tags `fixed_size` as the active field of `state`, and `drop` runs once, so nothing
                // reads `state` after the take.
                let state = unsafe { ManuallyDrop::take(&mut self.state.fixed_size) };
                drop(state);
            }
            Tag::InternedGenericMap => {
                // SAFETY: `_cap` tags `generic_map` as the active field of `state`, and `drop` runs once, so nothing
                // reads `state` after the take.
                let state = unsafe { ManuallyDrop::take(&mut self.state.generic_map) };
                drop(state);
            }
            _ => unreachable!(),
        }
    }
}

impl Clone for InternedUnion {
    fn clone(&self) -> Self {
        // SAFETY: We use our tag (stored in `_cap`) to determine which field to access and clone, which
        // ensures we only access fields which are initialized.
        let state = unsafe {
            match self._cap {
                Tag::InternedFixedSize => InternedStateUnion {
                    fixed_size: self.state.fixed_size.clone(),
                },
                Tag::InternedGenericMap => InternedStateUnion {
                    generic_map: self.state.generic_map.clone(),
                },
                _ => unreachable!(),
            }
        };

        Self { state, _cap: self._cap }
    }
}

#[repr(C)]
union InternedStateUnion {
    fixed_size: ManuallyDrop<self::interning::fixed_size::StringState>,
    generic_map: ManuallyDrop<self::interning::map::StringState>,
}

#[repr(C)]
struct SharedUnion {
    ptr: NonNull<str>, // Fields one and two
    _cap: Tag,         // Field three.
}

impl SharedUnion {
    #[inline]
    const fn as_str(&self) -> &str {
        // SAFETY: The pointee is still live by virtue of being held in an `Arc`.
        unsafe { self.ptr.as_ref() }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InlinedUnion {
    // Data is arranged as contiguous string data followed by the endian-specific length/discriminant byte.
    data: [u8; INLINED_STR_DATA_BUF_LEN], // Fields one, two, and three.
}

impl InlinedUnion {
    #[inline]
    fn as_str(&self) -> &str {
        let len = self.data[INLINED_STR_MAX_LEN] as usize;

        // SAFETY: We know our data is valid UTF-8 since we only ever derive inlined strings from a valid string
        // reference.
        unsafe { from_utf8_unchecked(&self.data[0..len]) }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DiscriminantUnion {
    // Fields one, two, and three. The active discriminant byte is selected by `INLINED_STR_TAG_INDEX`.
    data: [u8; INLINED_STR_DATA_BUF_LEN],
}

#[derive(Debug, Eq, PartialEq)]
enum UnionType {
    Empty,
    Owned,
    Static,
    InternedFixedSize,
    InternedGenericMap,
    Inlined,
    Shared,
}

impl UnionType {
    #[inline]
    const fn is_owned(&self) -> bool {
        matches!(self, UnionType::Owned)
    }
}

impl DiscriminantUnion {
    #[inline]
    const fn get_union_type(&self) -> UnionType {
        // At a high level, we encode the type of the union into one byte of the struct, which overlaps with the
        // high byte of the third machine word: the capacity of owned strings, the length of an inlined string,
        // and the unused/tag field of other string types.
        //
        // Our logic is simple here:
        //
        // - Allocations can only ever be as large as `isize::MAX`, which means that the top-most bit of the capacity
        //   value would never be used for a valid allocation.
        // - In turn, the length of a string can also only ever be as large as `isize::MAX`, which means that the
        //   top-most bit of the length byte for any string type would never be used
        // - Inlined strings can only ever be as long as the endian-specific inline capacity, which means that the
        //   top-most bit of the length byte for an inlined string would never be used.
        // - Static strings and interned strings only occupy the first two fields, which means their capacity should not
        //   be used.
        //
        // As such, we encode the possible string types as follows:
        //
        // - when all fields are zero, we have an empty string
        // - when the tag byte has the top bit set, we have an owned string
        // - when the tag byte does _not_ have the top bit set, and the value is less than or equal to the inline
        //   capacity, we have an inlined string
        // - when the tag byte does _not_ have the top bit set, and the value is greater than the inline capacity, we
        //   interpret the specific value of the tag byte as a discriminant for the remaining string types (static,
        //   interned, etc)
        //
        // The tag byte is the byte where the upper-most bits of the third machine word are stored. This overlaps the
        // high byte of an owned string's capacity, the length byte of an inlined string, and the unused/tag field of
        // static, interned, and shared strings. The actual byte index differs by endianness: little-endian uses the
        // last byte of the layout, while big-endian uses the first byte of the third machine word.
        //
        // The little-endian layout for an inlined string and an owned string looks like this:
        //
        //                ~ an inlined string, "hello, world", with a length of 12 (0C) ~
        //      ┌───────────────────────────────────────────────────────────────────────────────┐
        //      │ 68 65 6C 6C 6F 20 77 6F    72 6C 64 21 ?? ?? ?? ??    ?? ?? ?? ?? ?? ?? ?? 0C │
        //      └───────────────────────────────────────────────────────────────────────────────┘
        //                                                                                    ▲
        //                                                                                    ├──── tag byte
        //                          ~ an owned string with a capacity of 64 ~                 ▼
        //      ┌─────────────────────────┐┌─────────────────────────┐┌─────────────────────────┐
        //      │ ?? ?? ?? ?? ?? ?? ?? ?? ││ ?? ?? ?? ?? ?? ?? ?? ?? ││ 40 00 00 00 00 00 00 80 │
        //      └─────────────────────────┘└─────────────────────────┘└─────────────────────────┘
        //                                                                                    ▲
        //                 original capacity: 64                  (0x0000000000000040)        │
        //                 "tagged" capacity: 9223372036854775872 (0x8000000000000040)        │
        //                                                           ▲                        │
        //                     (tag bit) ────────────────────────────┘                        │
        //                                                                                    │
        //                       inlined tag byte (0x0C)  [0 0 0 0 1 1 0 0] ◀────────────────┤
        //                       owned tag byte (0x80)    [1 0 0 0 0 0 0 0] ◀────────────────┤
        //                                                                                    │
        //                       maximum little-endian inline length                           │
        //                       23 (0x17)                [0 0 0 1 0 1 1 1] ◀────────────────┤
        //                                                                                    │
        //                       "owned" discriminant                                         │
        //                       bitmask (any X bit)       [X X X ? ? ? ? ?] ◀────────────────┘
        //
        // Given that we know an inlined string cannot be any longer than the inline capacity, we know that the
        // top-most bit in the tag byte can never be set, as it would imply a length of _at least_ 128. With that, we
        // utilize invariant #3 of `Inner` -- allocations can never be larger than `isize::MAX` -- which lets us
        // safely "tag" an owned string's capacity -- setting the upper most bit to 1 -- to indicate that it's an
        // owned string.

        // If the top bit is set, we know we're dealing with an owned string.
        let tag_byte = self.data[INLINED_STR_TAG_INDEX];

        if is_tagged(tag_byte) {
            return UnionType::Owned;
        }

        // The top-most bit has to be set for an owned string, but isn't set for any other type, so try differentiating
        // at this point.
        match tag_byte {
            // Empty string. Easy.
            0 => UnionType::Empty,

            // Anything between 1 and INLINED_STR_MAX_LEN, inclusive, is an inlined string.
            1..=INLINED_STR_MAX_LEN_U8 => UnionType::Inlined,

            // These are fixed values above the inline capacity and below the owned-string tag bit, so we just match
            // them directly.
            UNION_TYPE_TAG_VALUE_STATIC => UnionType::Static,
            UNION_TYPE_TAG_VALUE_INTERNED_FIXED_SIZE => UnionType::InternedFixedSize,
            UNION_TYPE_TAG_VALUE_INTERNED_GENERIC_MAP => UnionType::InternedGenericMap,
            UNION_TYPE_TAG_VALUE_SHARED => UnionType::Shared,

            // If we haven't matched any specific type tag value, then this is something else that we don't handle or
            // know about... which we handle as just acting like we're an empty string for simplicity.
            _ => UnionType::Empty,
        }
    }
}

/// The core data structure for holding all different string variants.
///
/// This union has six data fields -- one for each possible string variant -- and a discriminant field, used to
/// determine which string variant is actually present. The discriminant field interrogates the bits in each machine
/// word field (all variants are three machine words) to determine which bit patterns are valid or not for a given
/// variant, allowing the string variant to be authoritatively determined.
///
/// # Invariants
///
/// This code depends on a number of invariants in order to work correctly:
///
/// 1. Only used on 64-bit little- or big-endian platforms. (checked at compile-time via _INVARIANTS_CHECK)
/// 2. The data pointers for `String` and `&'static str` can't ever be null when the strings are non-empty.
/// 3. Allocations can never be larger than `isize::MAX` (see [here][rust_isize_alloc_limit]), meaning that any
///    length/capacity field for a string can't ever be larger than `isize::MAX`, implying the highest bit for
///    length/capacity should always be 0.
/// 4. An inlined string can only hold bytes before the endian-specific tag byte, meaning that the length byte for that
///    string can never exceed the inline capacity. (_We_ have to provide this invariant, which is handled in
///    `Inner::try_inlined`.)
///
/// [rust_isize_alloc_limit]: https://doc.rust-lang.org/stable/std/alloc/struct.Layout.html#method.from_size_align
union Inner {
    empty: EmptyUnion,
    owned: OwnedUnion,
    static_: StaticUnion,
    interned: ManuallyDrop<InternedUnion>,
    shared: ManuallyDrop<SharedUnion>,
    inlined: InlinedUnion,
    discriminant: DiscriminantUnion,
}

impl Inner {
    const fn empty() -> Self {
        Self {
            empty: EmptyUnion::new(),
        }
    }

    fn owned(value: String) -> Self {
        match value.capacity() {
            // The string we got is empty.
            0 => Self::empty(),
            cap => {
                let mut value = value.into_bytes();

                let ptr = value.as_mut_ptr();
                let len = value.len();

                // We're taking ownership of the underlying string allocation so we can't let it drop.
                std::mem::forget(value);

                Self {
                    owned: OwnedUnion {
                        ptr,
                        len,
                        cap: tag_cap(cap),
                    },
                }
            }
        }
    }

    const fn static_str(value: &'static str) -> Self {
        match value.len() {
            0 => Self::empty(),
            _ => Self {
                static_: StaticUnion {
                    value,
                    _cap: Tag::Static,
                },
            },
        }
    }

    fn interned(value: InternedString) -> Self {
        match value.len() {
            0 => Self::empty(),
            _len => {
                let (state, tag) = match value.into_state() {
                    InternedStringState::FixedSize(fixed_size) => (
                        InternedStateUnion {
                            fixed_size: ManuallyDrop::new(fixed_size),
                        },
                        Tag::InternedFixedSize,
                    ),
                    InternedStringState::GenericMap(generic_map) => (
                        InternedStateUnion {
                            generic_map: ManuallyDrop::new(generic_map),
                        },
                        Tag::InternedGenericMap,
                    ),
                };

                Self {
                    interned: ManuallyDrop::new(InternedUnion { state, _cap: tag }),
                }
            }
        }
    }

    fn shared(value: Arc<str>) -> Self {
        match value.len() {
            0 => Self::empty(),
            _len => Self {
                shared: ManuallyDrop::new(SharedUnion {
                    // SAFETY: We know `ptr` is non-null because `Arc::into_raw` is called on a valid `Arc<str>`.
                    ptr: unsafe { NonNull::new_unchecked(Arc::into_raw(value).cast_mut()) },
                    _cap: Tag::Shared,
                }),
            },
        }
    }

    fn try_inlined(value: &str) -> Option<Self> {
        match value.len() {
            0 => Some(Self::empty()),
            len => {
                if len > INLINED_STR_MAX_LEN {
                    return None;
                }

                let mut data = [0; INLINED_STR_DATA_BUF_LEN];

                // SAFETY: We know it fits because we just checked that the string length is within the inline capacity.
                data[INLINED_STR_MAX_LEN] = len as u8;

                let buf = value.as_bytes();
                data[0..len].copy_from_slice(buf);

                Some(Self {
                    inlined: InlinedUnion { data },
                })
            }
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        // SAFETY: Every variant of `Inner` initializes all three words, so reading the bytes of `discriminant` is
        // valid.
        let union_type = unsafe { self.discriminant.get_union_type() };
        match union_type {
            UnionType::Empty => "",
            UnionType::Owned => {
                // SAFETY: `union_type` is `Owned`, so that variant is the active one. See the invariants on `Inner`.
                let owned = unsafe { &self.owned };
                owned.as_str()
            }
            UnionType::Static => {
                // SAFETY: `union_type` is `Static`, so that variant is the active one. See the invariants on `Inner`.
                let static_ = unsafe { &self.static_ };
                static_.as_str()
            }
            UnionType::InternedFixedSize => {
                // SAFETY: `union_type` is `InternedFixedSize`, so `interned` is the active variant and its tag selects
                // `fixed_size`.
                let interned = unsafe { &self.interned.state.fixed_size };
                interned.as_str()
            }
            UnionType::InternedGenericMap => {
                // SAFETY: `union_type` is `InternedGenericMap`, so `interned` is the active variant and its tag selects
                // `generic_map`.
                let interned = unsafe { &self.interned.state.generic_map };
                interned.as_str()
            }
            UnionType::Shared => {
                // SAFETY: `union_type` is `Shared`, so that variant is the active one. See the invariants on `Inner`.
                let shared = unsafe { &self.shared };
                shared.as_str()
            }
            UnionType::Inlined => {
                // SAFETY: `union_type` is `Inlined`, so that variant is the active one. See the invariants on `Inner`.
                let inlined = unsafe { &self.inlined };
                inlined.as_str()
            }
        }
    }

    #[inline]
    const fn get_union_type(&self) -> UnionType {
        // SAFETY: Every variant of `Inner` initializes all three words, so reading the bytes of `discriminant` is
        // valid.
        unsafe { self.discriminant.get_union_type() }
    }

    fn into_owned(mut self) -> String {
        // SAFETY: Every variant of `Inner` initializes all three words, so reading the bytes of `discriminant` is
        // valid.
        let union_type = unsafe { self.discriminant.get_union_type() };
        match union_type {
            UnionType::Empty => String::new(),
            UnionType::Owned => {
                // We're (`Inner`) being consumed here, but we need to update our internal state to ensure that our drop
                // logic doesn't try to double free the string allocation.
                // SAFETY: `union_type` is `Owned`, so that variant is the active one. See the invariants on `Inner`.
                let owned = unsafe { self.owned };
                self.empty = EmptyUnion::new();

                owned.into_owned()
            }
            UnionType::Static => {
                // SAFETY: `union_type` is `Static`, so that variant is the active one. See the invariants on `Inner`.
                let static_ = unsafe { self.static_ };
                static_.as_str().to_owned()
            }
            UnionType::InternedFixedSize => {
                // SAFETY: `union_type` is `InternedFixedSize`, so `interned` is the active variant and its tag selects
                // `fixed_size`.
                let interned = unsafe { &self.interned.state.fixed_size };
                interned.as_str().to_owned()
            }
            UnionType::InternedGenericMap => {
                // SAFETY: `union_type` is `InternedGenericMap`, so `interned` is the active variant and its tag selects
                // `generic_map`.
                let interned = unsafe { &self.interned.state.generic_map };
                interned.as_str().to_owned()
            }
            UnionType::Shared => {
                // SAFETY: `union_type` is `Shared`, so that variant is the active one. See the invariants on `Inner`.
                let shared = unsafe { &self.shared };
                shared.as_str().to_owned()
            }
            UnionType::Inlined => {
                // SAFETY: `union_type` is `Inlined`, so that variant is the active one. See the invariants on `Inner`.
                let inlined = unsafe { self.inlined };
                inlined.as_str().to_owned()
            }
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // SAFETY: Every variant of `Inner` initializes all three words, so reading the bytes of `discriminant` is
        // valid.
        let union_type = unsafe { self.discriminant.get_union_type() };
        match union_type {
            UnionType::Owned => {
                // SAFETY: `union_type` is `Owned`, so that variant is the active one. See the invariants on `Inner`.
                let owned = unsafe { &mut self.owned };

                let ptr = owned.ptr;
                let len = owned.len;
                let cap = untag_cap(owned.cap);

                // SAFETY: The pointer has to be non-null, because we only ever construct an owned variant when the
                // `String` has a non-zero capacity, which implies a valid allocation, and thus a valid, non-null
                // pointer.
                let data = unsafe { Vec::<u8>::from_raw_parts(ptr, len, cap) };
                drop(data);
            }
            UnionType::InternedFixedSize | UnionType::InternedGenericMap => {
                // SAFETY: `union_type` is an interned variant, so `interned` is the active variant.
                let interned = unsafe { &mut self.interned };

                // SAFETY: We're already dropping `Inner`, so nothing else can use the `InternedString` value after we
                // consume it here.
                let data = unsafe { ManuallyDrop::take(interned) };
                drop(data);
            }
            UnionType::Shared => {
                // SAFETY: `union_type` is `Shared`, so that variant is the active one. See the invariants on `Inner`.
                let shared = unsafe { &mut self.shared };

                // Decrement the strong count before we drop, ensuring the `Arc` has a chance to clean itself up if this
                // is the less strong reference.
                //
                // SAFETY: We know `shared.ptr` was obtained from `Arc::into_raw`, so it's valid to decrement on. We
                // also know the backing storage is still live because it has to be by virtue of us being here.
                unsafe {
                    Arc::decrement_strong_count(shared.ptr.as_ptr().cast_const());
                }
            }
            _ => {}
        }
    }
}

impl Clone for Inner {
    fn clone(&self) -> Self {
        // SAFETY: Every variant of `Inner` initializes all three words, so reading the bytes of `discriminant` is
        // valid.
        let union_type = unsafe { self.discriminant.get_union_type() };
        match union_type {
            UnionType::Empty => Self::empty(),
            UnionType::Owned => {
                // SAFETY: `union_type` is `Owned`, so that variant is the active one. See the invariants on `Inner`.
                let owned = unsafe { self.owned };
                let s = owned.as_str();

                // We specifically try to inline here.
                //
                // At a high-level, when we're _given_ an owned string, we avoid inlining because we don't want to trash
                // the underlying allocation since we may be asked to give it back later (via `MetaString::into_owned`).
                // However, when we're _cloning_, we'd rather avoiding allocating if we can help it.
                Self::try_inlined(s).unwrap_or_else(|| Self::owned(s.to_owned()))
            }
            UnionType::Static => Self {
                // SAFETY: `union_type` is `Static`, so that variant is the active one. See the invariants on `Inner`.
                static_: unsafe { self.static_ },
            },
            UnionType::InternedFixedSize | UnionType::InternedGenericMap => Self {
                // SAFETY: `union_type` is an interned variant, so `interned` is the active variant.
                interned: unsafe { self.interned.clone() },
            },
            UnionType::Shared => {
                // SAFETY: `union_type` is `Shared`, so that variant is the active one. See the invariants on `Inner`.
                let shared = unsafe { &self.shared };

                // We have to increment the strong count before cloning.
                //
                // SAFETY: We know `shared.ptr` was obtained from `Arc::into_raw`. We also know that if we're cloning
                // this value, that the underlying `Arc` must still be live, since we're holding a reference to it.
                unsafe {
                    Arc::increment_strong_count(shared.ptr.as_ptr().cast_const());
                }

                Self {
                    shared: ManuallyDrop::new(SharedUnion {
                        ptr: shared.ptr,
                        _cap: Tag::Shared,
                    }),
                }
            }
            UnionType::Inlined => Self {
                // SAFETY: `union_type` is `Inlined`, so that variant is the active one. See the invariants on `Inner`.
                inlined: unsafe { self.inlined },
            },
        }
    }
}

// SAFETY: None of our union variants are tied to the original thread they were created on.
unsafe impl Send for Inner {}

// SAFETY: None of our union variants use any form of interior mutability and are thus safe to be shared between
// threads.
unsafe impl Sync for Inner {}

/// An immutable string type that abstracts over various forms of string storage.
///
/// Normally, developers will work with either `String` (owned) or `&str` (borrowed) when dealing with strings. In some
/// cases, though, it can be useful to work with strings that use alternative storage, such as those that are atomically
/// shared (for example, `InternedString`). While using those string types themselves isn't complex, using them and
/// _also_ supporting normal string types can be complex.
///
/// `MetaString` is an opinionated string type that abstracts over the normal string types like `String` and `&str`
/// while also supporting alternative storage, such as interned strings from `FixedSizeInterner`, unifying these
/// different variants behind a single concrete type.
///
/// ## Supported types
///
/// `MetaString` supports the following "variants":
///
/// - owned (`String` and non-inlineable `&str`)
/// - static (`&'static str`)
/// - interned (`InternedString`)
/// - shared (`Arc<str>`)
/// - inlined (up to 23 bytes on little-endian platforms, and up to 16 bytes on big-endian platforms)
///
/// ### Owned and borrowed strings
///
/// `MetaString` can be created from `String` and `&str` directly. For owned scenarios (`String`), the string value is
/// simply wrapped. For borrowed strings, we attempt to inline them (see more below) or, if they can't be inlined, they
/// are copied into a new `String`.
///
/// ### Static strings
///
/// `MetaString` can be created from `&'static str` directly. This is useful for string literals and other static
/// strings that are too large to be inlined.
///
/// ### Interned strings
///
/// `MetaString` can also be created from `InternedString`, which is a string that has been interned (using an interner
/// like [`FixedSizeInterner`][crate::interning::FixedSizeInterner] or
/// [`GenericMapInterner`][crate::interning::GenericMapInterner]). Interned strings are essentially a combination of the
/// properties of `Arc<T>` -- owned wrappers around an atomically reference counted piece of data -- and a fixed-size
/// buffer, where we allocate one large buffer, and write many small strings into it, and provide references to those
/// strings through `InternedString`.
///
/// ### Shared strings
///
/// `MetaString` can be created from `Arc<str>`, which is a string slice that can be atomically shared between threads.
/// This is a simpler version of interned strings where strict memory control and re-use isn't required.
///
/// ### Inlined strings
///
/// Finally, `MetaString` can also be created by inlining small strings into `MetaString` itself, avoiding the need for
/// any backing allocation. "Small string optimization" is a common optimization for string types where small strings
/// can be stored directly in a string type itself by utilizing a "union"-style layout.
///
/// As `MetaString` utilizes such a layout, we can provide a small string optimization that allows for strings up to 23
/// bytes in length on little-endian platforms, and up to 16 bytes in length on big-endian platforms.
///
/// ## Conversion methods
///
/// Implementations of `From<T>` exist for all of the aforementioned types to allow for easily converting to
/// `MetaString`. Once a caller has a `MetaString` value, they're generally expected to interact with the string in a
/// read-only way, as `MetaString` can be dereferenced directly to `&str`.
///
/// If a caller needs to be able to modify the string data, they can call `into_owned` to get an owned version of the
/// string, make their modifications to the owned version, and then convert that back to `MetaString`.
#[derive(Clone)]
pub struct MetaString {
    inner: Inner,
}

impl MetaString {
    /// Creates an empty `MetaString`.
    ///
    /// This doesn't allocate.
    pub const fn empty() -> Self {
        Self { inner: Inner::empty() }
    }

    /// Creates a new `MetaString` from the given static string.
    ///
    /// This doesn't allocate.
    pub const fn from_static(s: &'static str) -> Self {
        Self {
            inner: Inner::static_str(s),
        }
    }

    /// Attempts to create a new `MetaString` from the given string if it can be inlined.
    pub fn try_inline(s: &str) -> Option<Self> {
        Inner::try_inlined(s).map(|inner| Self { inner })
    }

    /// Creates a new `MetaString` from the given string, using the provided interner.
    ///
    /// The string is inlined if possible. If it can't be inlined, the interner is tried. If interning fails, an owned
    /// string is allocated.
    pub fn from_interner<I>(s: &str, interner: &I) -> Self
    where
        I: Interner,
    {
        if let Some(inlined) = Self::try_inline(s) {
            return inlined;
        }
        if let Some(interned) = interner.try_intern(s) {
            return Self::from(interned);
        }
        Self::from(s.to_owned())
    }

    /// Returns `true` if `self` has a length of zero bytes.
    pub fn is_empty(&self) -> bool {
        self.deref().is_empty()
    }

    /// Returns `true` if `self` can be cheaply cloned.
    pub const fn is_cheaply_cloneable(&self) -> bool {
        // If we're wrapping an owned string, cloning means cloning that allocation. All other types are cheap to clone.
        !self.inner.get_union_type().is_owned()
    }

    /// Consumes `self` and returns an owned `String`.
    ///
    /// If the `MetaString` is already owned, this will simply return the inner `String` directly. Otherwise, this will
    /// allocate an owned version (`String`) of the string data.
    pub fn into_owned(self) -> String {
        self.inner.into_owned()
    }
}

#[cfg(feature = "trace-model")]
impl libdd_trace_model::TraceText for MetaString {
    fn from_static(s: &'static str) -> Self {
        MetaString::from_static(s)
    }
}

impl Default for MetaString {
    fn default() -> Self {
        Self::empty()
    }
}

impl hash::Hash for MetaString {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.deref().hash(state)
    }
}

impl PartialEq<str> for MetaString {
    fn eq(&self, other: &str) -> bool {
        self.deref() == other
    }
}

impl PartialEq<&str> for MetaString {
    fn eq(&self, other: &&str) -> bool {
        self.deref() == *other
    }
}

impl PartialEq<MetaString> for MetaString {
    fn eq(&self, other: &MetaString) -> bool {
        self.deref() == other.deref()
    }
}

impl Eq for MetaString {}

impl PartialOrd for MetaString {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MetaString {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.deref().cmp(other.deref())
    }
}

impl Borrow<str> for MetaString {
    fn borrow(&self) -> &str {
        self.deref()
    }
}

impl Serialize for MetaString {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.deref())
    }
}

impl<'de> Deserialize<'de> for MetaString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct MetaStringVisitor;

        impl<'de> serde::de::Visitor<'de> for MetaStringVisitor {
            type Value = MetaString;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(MetaString::from(v))
            }
        }

        deserializer.deserialize_str(MetaStringVisitor)
    }
}

impl From<String> for MetaString {
    fn from(s: String) -> Self {
        Self { inner: Inner::owned(s) }
    }
}

impl From<&str> for MetaString {
    fn from(s: &str) -> Self {
        Self::try_inline(s).unwrap_or_else(|| Self::from(s.to_owned()))
    }
}

impl From<Cow<'_, str>> for MetaString {
    /// Converts a borrowed string as [`From<&str>`] does, inlining it when it's short enough, and keeps an owned string
    /// without copying it.
    fn from(s: Cow<'_, str>) -> Self {
        match s {
            Cow::Borrowed(s) => Self::from(s),
            Cow::Owned(s) => Self::from(s),
        }
    }
}

impl From<InternedString> for MetaString {
    fn from(s: InternedString) -> Self {
        Self {
            inner: Inner::interned(s),
        }
    }
}

impl From<Arc<str>> for MetaString {
    fn from(s: Arc<str>) -> Self {
        Self {
            inner: Inner::shared(s),
        }
    }
}

impl From<MetaString> for protobuf::Chars {
    fn from(value: MetaString) -> Self {
        value.into_owned().into()
    }
}

impl<'a> From<&'a MetaString> for protobuf::Chars {
    fn from(value: &'a MetaString) -> Self {
        // TODO: We're foregoing additional code/complexity to recover a static reference, when our string storage is
        // static, in order to optimize the conversion to `Bytes` and then `Chars`.
        //
        // Static strings being written to Protocol Buffers should be decently rare across the codebase, so no biggie
        // for now.
        value.deref().into()
    }
}

impl Deref for MetaString {
    type Target = str;

    fn deref(&self) -> &str {
        self.inner.as_str()
    }
}

impl AsRef<str> for MetaString {
    fn as_ref(&self) -> &str {
        self.deref()
    }
}

impl fmt::Debug for MetaString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(f)
    }
}

impl fmt::Display for MetaString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.deref().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use std::{borrow::Cow, num::NonZeroUsize, sync::Arc};

    use proptest::{prelude::*, proptest};

    use super::{
        interning::GenericMapInterner, CheapMetaString, InlinedUnion, Inner, MetaString, UnionType,
        INLINED_STR_MAX_LEN, INLINED_STR_TAG_INDEX, UNION_TYPE_TAG_VALUE_INTERNED_FIXED_SIZE,
        UNION_TYPE_TAG_VALUE_INTERNED_GENERIC_MAP, UNION_TYPE_TAG_VALUE_SHARED, UNION_TYPE_TAG_VALUE_STATIC,
    };
    use crate::interning::{FixedSizeInterner, Interner as _};

    fn discriminant_byte(inner: &Inner) -> u8 {
        // SAFETY: Every variant of `Inner` initializes all three words.
        unsafe { inner.discriminant.data[INLINED_STR_TAG_INDEX] }
    }

    #[test]
    fn struct_sizes() {
        // Overall, we expect `MetaString`, and thus `Inner`, to always be three machine words.
        assert_eq!(std::mem::size_of::<MetaString>(), std::mem::size_of::<usize>() * 3);
        assert_eq!(std::mem::size_of::<Inner>(), std::mem::size_of::<usize>() * 3);

        // We also expect all of inlined union variant to be the exact size of `Inner`, which means we're properly
        // maximizing the available space for inlining.
        assert_eq!(std::mem::size_of::<InlinedUnion>(), std::mem::size_of::<Inner>());
    }

    #[test]
    fn inline_capacity_matches_target_endianness() {
        let expected_inline_capacity = if cfg!(target_endian = "little") { 23 } else { 16 };

        assert_eq!(INLINED_STR_MAX_LEN, expected_inline_capacity);
    }

    #[test]
    fn discriminant_byte_tracks_endian_specific_variant_tags() {
        let owned = MetaString::from(String::from("owned-value"));
        assert_eq!(owned.inner.get_union_type(), UnionType::Owned);
        assert!(discriminant_byte(&owned.inner) & 0b1000_0000 != 0);

        let static_value = MetaString::from_static("static-value");
        assert_eq!(static_value.inner.get_union_type(), UnionType::Static);
        assert_eq!(discriminant_byte(&static_value.inner), UNION_TYPE_TAG_VALUE_STATIC);

        let shared = MetaString::from(Arc::<str>::from("shared-value"));
        assert_eq!(shared.inner.get_union_type(), UnionType::Shared);
        assert_eq!(discriminant_byte(&shared.inner), UNION_TYPE_TAG_VALUE_SHARED);

        let fixed_size_interner = FixedSizeInterner::<1>::new(NonZeroUsize::new(1024).unwrap());
        let fixed_size = MetaString::from(fixed_size_interner.try_intern("fixed-size-value").unwrap());
        assert_eq!(fixed_size.inner.get_union_type(), UnionType::InternedFixedSize);
        assert_eq!(
            discriminant_byte(&fixed_size.inner),
            UNION_TYPE_TAG_VALUE_INTERNED_FIXED_SIZE
        );

        let generic_map_interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
        let generic_map = MetaString::from(generic_map_interner.try_intern("generic-map-value").unwrap());
        assert_eq!(generic_map.inner.get_union_type(), UnionType::InternedGenericMap);
        assert_eq!(
            discriminant_byte(&generic_map.inner),
            UNION_TYPE_TAG_VALUE_INTERNED_GENERIC_MAP
        );
    }

    #[test]
    fn inlined_string_uses_every_byte_before_tag_byte() {
        let input = "a".repeat(INLINED_STR_MAX_LEN);
        let meta = MetaString::try_inline(&input).expect("input should fit exactly in inline storage");

        assert_eq!(meta.inner.get_union_type(), UnionType::Inlined);
        assert_eq!(discriminant_byte(&meta.inner), INLINED_STR_MAX_LEN as u8);
        // SAFETY: The assertions above show that `try_inline` produced the `Inlined` variant.
        let inlined = unsafe { meta.inner.inlined };
        assert_eq!(&inlined.data[..INLINED_STR_MAX_LEN], input.as_bytes());
    }

    #[test]
    fn inlined_string_rejects_one_byte_past_tag_byte() {
        let input = "a".repeat(INLINED_STR_MAX_LEN + 1);

        assert!(MetaString::try_inline(&input).is_none());
    }

    #[test]
    fn static_str_inlineable() {
        // We always use the static variant, even if the string is inlineable, because this lets us make
        // `from_static` const.
        let s = "hello";
        let meta = MetaString::from_static(s);

        assert_eq!(meta.inner.get_union_type(), UnionType::Static);
        assert_eq!(s, &*meta);
        assert_eq!(s, meta.into_owned());
    }

    #[test]
    fn static_str_not_inlineable() {
        let s = "hello there, world! it's me, margaret!";
        let meta = MetaString::from_static(s);

        assert_eq!(s, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Static);
        assert_eq!(s, meta.into_owned());
    }

    #[test]
    fn owned_string() {
        let s_orig = "hello";
        let s = String::from(s_orig);
        let meta = MetaString::from(s);

        assert_eq!(s_orig, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Owned);
        assert_eq!(s_orig, meta.into_owned());
    }

    #[test]
    fn inlined_string() {
        let s = "hello";
        let meta = MetaString::from(s);

        assert_eq!(s, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Inlined);
        assert_eq!(s, meta.into_owned());
    }

    #[test]
    fn cow_string() {
        let meta = MetaString::from(Cow::Borrowed("hello"));
        assert_eq!(&*meta, "hello");
        assert_eq!(meta.inner.get_union_type(), UnionType::Inlined);

        let long = "a borrowed string too long to inline";
        assert!(long.len() > INLINED_STR_MAX_LEN);
        let meta = MetaString::from(Cow::Borrowed(long));
        assert_eq!(&*meta, long);
        assert_eq!(meta.inner.get_union_type(), UnionType::Owned);

        // An owned string keeps its allocation, even when it's short enough to inline.
        let owned = String::from("hello");
        let ptr = owned.as_ptr();
        let meta = MetaString::from(Cow::<str>::Owned(owned));
        assert_eq!(&*meta, "hello");
        assert_eq!(meta.inner.get_union_type(), UnionType::Owned);
        assert_eq!(meta.as_ptr(), ptr);
    }

    #[test]
    fn interned_string() {
        let intern_str = "hello interned str!";

        let fs_interner = FixedSizeInterner::<1>::new(NonZeroUsize::new(1024).unwrap());
        let s = fs_interner.try_intern(intern_str).unwrap();
        assert_eq!(intern_str, &*s);

        let meta = MetaString::from(s);
        assert_eq!(intern_str, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::InternedFixedSize);
        assert_eq!(intern_str, meta.into_owned());

        let gm_interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
        let s = gm_interner.try_intern(intern_str).unwrap();
        assert_eq!(intern_str, &*s);

        let meta = MetaString::from(s);
        assert_eq!(intern_str, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::InternedGenericMap);
        assert_eq!(intern_str, meta.into_owned());
    }

    #[test]
    fn shared_string() {
        let shared_str = "hello shared str!";

        let s = Arc::<str>::from(shared_str);
        assert_eq!(shared_str, &*s);

        let meta = MetaString::from(s);
        assert_eq!(shared_str, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Shared);
        assert_eq!(shared_str, meta.into_owned());
    }

    #[test]
    fn meta_string_sorts_by_string_value() {
        let mut values = [
            MetaString::from("gamma"),
            MetaString::from("alpha"),
            MetaString::from("beta"),
        ];
        values.sort();

        assert_eq!(
            values.iter().map(|value| &**value).collect::<Vec<_>>(),
            ["alpha", "beta", "gamma"]
        );
    }

    #[test]
    fn protobuf_chars_conversions_preserve_value() {
        let chars: protobuf::Chars = MetaString::from("protobuf-value").into();
        let chars_ref: &str = chars.as_ref();
        assert_eq!(chars_ref, "protobuf-value");

        let meta = MetaString::from("protobuf-ref-value");
        let chars: protobuf::Chars = (&meta).into();
        let chars_ref: &str = chars.as_ref();
        assert_eq!(chars_ref, "protobuf-ref-value");
    }

    #[test]
    fn cheap_meta_string_trait_reports_cheap_clone_availability() {
        let shared = MetaString::from(Arc::<str>::from("shared-value"));
        assert_eq!(shared.try_cheap_clone().as_deref(), Some("shared-value"));

        let owned = MetaString::from(String::from("owned-value"));
        assert!(owned.try_cheap_clone().is_none());
    }

    #[test]
    fn shared_string_clone() {
        let shared_str = "hello shared str!";
        let s = Arc::<str>::from(shared_str);
        let meta = MetaString::from(s);

        // Clone the `MetaString` to make sure we can still access the original string.
        let meta2 = meta.clone();
        assert_eq!(shared_str, &*meta2);

        // Drop the original `MetaString` to ensure we can still access the string from our clone after going through
        // the drop logic for the shared variant.
        drop(meta);
        assert_eq!(shared_str, &*meta2);
    }

    #[test]
    fn empty_string_shared() {
        let shared_str = "";

        let s = Arc::<str>::from(shared_str);
        assert_eq!(shared_str, &*s);

        let meta = MetaString::from(s);
        assert_eq!(shared_str, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Empty);
        assert_eq!(shared_str, meta.into_owned());
    }

    #[test]
    fn empty_string_interned() {
        let intern_str = "";

        let interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
        let s = interner.try_intern(intern_str).unwrap();
        assert_eq!(intern_str, &*s);

        let meta = MetaString::from(s);
        assert_eq!(intern_str, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Empty);
        assert_eq!(intern_str, meta.into_owned());
    }

    #[test]
    fn empty_string_static() {
        let s = "";

        let meta = MetaString::from_static(s);
        assert_eq!(s, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Empty);
        assert_eq!(s, meta.into_owned());
    }

    #[test]
    fn empty_string_inlined() {
        let s = "";

        let meta = MetaString::try_inline(s).expect("empty string definitely 'fits'");
        assert_eq!(s, &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Empty);
        assert_eq!(s, meta.into_owned());
    }

    #[test]
    fn empty_string_owned() {
        // When a string has capacity, we don't care if it's actually empty or not, because we want to preserve the
        // allocation... so our string here is empty but _does_ have capacity.
        let s = String::with_capacity(32);
        let actual_cap = s.capacity();

        let meta = MetaString::from(s);
        assert_eq!("", &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Owned);

        let owned = meta.into_owned();
        assert_eq!(owned.capacity(), actual_cap);
        assert_eq!("", owned);
    }

    #[test]
    fn empty_string_owned_zero_capacity() {
        // When a string has _no_ capacity, it's effectively empty, and we treat it that way.
        let s = String::new();

        let meta = MetaString::from(s);
        assert_eq!("", &*meta);
        assert_eq!(meta.inner.get_union_type(), UnionType::Empty);
        assert_eq!("", meta.into_owned());
    }

    #[test]
    fn is_cheaply_cloneable() {
        // Owned strings are never cheap to clone.
        let s =
            String::from("big ol' stringy string that can't be inlined and lives out its bleak existence in the heap");
        let ms = MetaString::from(s);
        assert!(!ms.is_cheaply_cloneable());

        // Empty strings are always cheap to clone.
        let ms = MetaString::empty();
        assert!(ms.is_cheaply_cloneable());

        // Inlined strings are always cheap to clone.
        let s = "hello";
        let ms = MetaString::try_inline(s).expect("inlined string should fit");
        assert!(ms.is_cheaply_cloneable());

        // Static strings are always cheap to clone.
        let s = "hello there, world! it's me, margaret!";
        let ms = MetaString::from_static(s);
        assert!(ms.is_cheaply_cloneable());

        // Interned strings are always cheap to clone.
        let interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
        let s = interner.try_intern("hello interned str!").unwrap();
        let ms = MetaString::from(s);
        assert!(ms.is_cheaply_cloneable());

        // Shared strings are always cheap to clone.
        let s = Arc::from("hello shared str!");
        let ms = MetaString::from(s);
        assert!(ms.is_cheaply_cloneable());
    }

    /// A string long enough that it can neither be inlined (>23 bytes) nor mistaken for an inlined string, used to
    /// force the non-inlined `MetaString` variants (owned/static/interned/shared).
    const LONG: &str = "this string is definitely longer than twenty-three bytes";

    fn hash_of(ms: &MetaString) -> u64 {
        use std::hash::{Hash as _, Hasher as _};

        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        ms.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn serde_round_trips_every_variant() {
        // The custom `Serialize`/`Deserialize` (a hand-written `Visitor`) must survive a real format round-trip for
        // every backing variant. Deserialization always reconstructs an inlined/owned string, so the invariant is
        // content equality, not variant identity.
        let interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
        let cases: Vec<(MetaString, &str)> = vec![
            (MetaString::empty(), ""),
            (MetaString::try_inline("hi").expect("fits inline"), "hi"),
            (MetaString::from_static(LONG), LONG),
            (MetaString::from(String::from(LONG)), LONG),
            (MetaString::from(interner.try_intern(LONG).expect("interns")), LONG),
            (MetaString::from(Arc::<str>::from(LONG)), LONG),
        ];

        for (ms, expected) in cases {
            let json = serde_json::to_string(&ms).expect("serialization should succeed");

            // Decoding the JSON as a plain `String` confirms the serialized form carries the raw string content.
            let as_plain: String = serde_json::from_str(&json).expect("serialized form should be a JSON string");
            assert_eq!(as_plain, expected, "serialized form should carry the string content");

            let back: MetaString = serde_json::from_str(&json).expect("deserialization should succeed");
            assert_eq!(back, expected, "deserialized value should match the original content");
            assert_eq!(ms, back, "round-trip should preserve equality");
        }
    }

    #[test]
    fn equal_content_hashes_equally_across_variants() {
        // `Hash` delegates to the string content, so two `MetaString`s holding identical bytes must hash equally even
        // when they use entirely different backing variants (otherwise they'd behave inconsistently as map keys).
        let interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
        let variants = [
            MetaString::from_static(LONG),
            MetaString::from(String::from(LONG)),
            MetaString::from(interner.try_intern(LONG).expect("interns")),
            MetaString::from(Arc::<str>::from(LONG)),
        ];

        // Confirm the fixtures really do exercise distinct backing variants.
        assert_eq!(variants[0].inner.get_union_type(), UnionType::Static);
        assert_eq!(variants[1].inner.get_union_type(), UnionType::Owned);
        assert_eq!(variants[2].inner.get_union_type(), UnionType::InternedGenericMap);
        assert_eq!(variants[3].inner.get_union_type(), UnionType::Shared);

        let expected_hash = hash_of(&variants[0]);
        for variant in &variants {
            assert_eq!(
                hash_of(variant),
                expected_hash,
                "hash must depend only on content, not the backing variant"
            );
            assert_eq!(
                *variant, variants[0],
                "equal content must compare equal across variants"
            );
        }

        // An inlined short string and a static short string with the same content must also agree.
        let inlined = MetaString::from("short");
        let static_ = MetaString::from_static("short");
        assert_eq!(inlined.inner.get_union_type(), UnionType::Inlined);
        assert_eq!(static_.inner.get_union_type(), UnionType::Static);
        assert_eq!(hash_of(&inlined), hash_of(&static_));
    }

    #[test]
    fn from_interner_inlines_short_strings() {
        // Step 1 of the documented fallback: an inlineable string is inlined and the interner is never consulted.
        let interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
        let ms = MetaString::from_interner("short", &interner);

        assert_eq!(ms.inner.get_union_type(), UnionType::Inlined);
        assert_eq!(ms, "short");
        assert_eq!(interner.len(), 0, "inlining must not add an interner entry");
    }

    #[test]
    fn from_interner_interns_non_inlineable_strings() {
        // Step 2 of the documented fallback: a non-inlineable string is interned when the interner has capacity.
        let interner = GenericMapInterner::new(NonZeroUsize::new(1024).unwrap());
        assert!(LONG.len() > INLINED_STR_MAX_LEN);

        let ms = MetaString::from_interner(LONG, &interner);

        assert_eq!(ms.inner.get_union_type(), UnionType::InternedGenericMap);
        assert_eq!(ms, LONG);
        assert_eq!(interner.len(), 1, "the string should have been interned");
    }

    #[test]
    fn from_interner_falls_back_to_owned_when_interner_is_full() {
        // Step 3 of the documented fallback: a non-inlineable string is allocated as an owned string when interning
        // fails (here, because the interner is far too small to hold it).
        let interner = GenericMapInterner::new(NonZeroUsize::new(16).unwrap());
        assert!(LONG.len() > INLINED_STR_MAX_LEN);

        let ms = MetaString::from_interner(LONG, &interner);

        assert_eq!(ms.inner.get_union_type(), UnionType::Owned);
        assert_eq!(ms, LONG);
        assert_eq!(
            interner.len(),
            0,
            "the interner had no room, so nothing should be interned"
        );
    }

    fn arb_unicode_str_max_len(max_len: usize) -> impl Strategy<Value = String> {
        ".{0,23}".prop_filter("resulting string is too long", move |s| s.len() <= max_len)
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(10000))]

        #[test]
        #[cfg_attr(miri, ignore)]
        fn property_test_inlined_string(
            input in arb_unicode_str_max_len(INLINED_STR_MAX_LEN),
        ) {
            assert!(input.len() <= INLINED_STR_MAX_LEN, "input should fit in the inline buffer");
            let meta = MetaString::try_inline(&input).expect("input should fit");

            if input.is_empty() {
                assert_eq!(meta.inner.get_union_type(), UnionType::Empty);
            } else {
                assert_eq!(input, &*meta);
                assert_eq!(meta.inner.get_union_type(), UnionType::Inlined);
            }
        }

        #[test]
        #[cfg_attr(miri, ignore)]
        fn property_test_owned_string(
            input in ".*",
        ) {
            let is_empty = input.is_empty();
            let meta = MetaString::from(input);

            if is_empty {
                assert_eq!(meta.inner.get_union_type(), UnionType::Empty);
            } else {
                assert_eq!(meta.inner.get_union_type(), UnionType::Owned);
            }
        }
    }
}
