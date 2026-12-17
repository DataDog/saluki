use std::{mem, slice::SliceIndex, sync::Arc};

use super::{Inner, MetaString, StringPattern, Tag, UnionType, UNION_TYPE_TAG_VALUE_SHARED};

// The tag is the most significant byte of the word. See `get_scaled_union_tag`.
const TAG_SHIFT: u32 = usize::BITS - u8::BITS;
const TAG_MASK: usize = usize::MAX << TAG_SHIFT;
// The start and length fields split the remaining bits equally.
const RANGE_BITS: u32 = TAG_SHIFT / 2;
const RANGE_MASK: usize = (1 << RANGE_BITS) - 1;

const START_FIELD: usize = RANGE_MASK;
const LEN_FIELD: usize = RANGE_MASK << RANGE_BITS;

// The start field, the length field, and the tag byte cover the whole word, with no overlap.
const _: () = assert!(START_FIELD & LEN_FIELD == 0);
const _: () = assert!(LEN_FIELD & TAG_MASK == 0);
const _: () = assert!(START_FIELD | LEN_FIELD | TAG_MASK == usize::MAX);
// The tag that `TaggedRange` reads is the byte that the discriminant reads.
const _: () = assert!(Tag::Shared as usize >> TAG_SHIFT == UNION_TYPE_TAG_VALUE_SHARED as usize);

/// The original tag and a range within the original owner, in one machine word.
///
/// A zero range means the entire owner. Empty views use `Inner::empty` instead. The owner pointers and their
/// metadata stay unchanged, so cloning and dropping always operate on the original allocation or interner entry.
#[derive(Clone, Copy)]
pub(super) struct TaggedRange(usize);

impl TaggedRange {
    pub(super) const fn full(tag: Tag) -> Self {
        Self(tag as usize)
    }

    pub(super) const fn tag(self) -> u8 {
        (self.0 >> TAG_SHIFT) as u8
    }

    fn start(self) -> usize {
        self.0 & START_FIELD
    }

    fn len(self) -> usize {
        (self.0 & LEN_FIELD) >> RANGE_BITS
    }

    fn with_range(self, start: usize, len: usize) -> Option<Self> {
        if start > RANGE_MASK || len > RANGE_MASK {
            return None;
        }

        Some(Self((self.0 & TAG_MASK) | (len << RANGE_BITS) | start))
    }

    #[inline]
    pub(super) fn as_str(self, owner: &str) -> &str {
        if self.0 & !TAG_MASK == 0 {
            return owner;
        }

        let start = self.start();
        // SAFETY: Only `Inner::view` creates partial ranges, from valid slices of this owner. Both fields are
        // bounded to 28 bits, so their sum cannot overflow on a supported platform.
        unsafe { owner.get_unchecked(start..start + self.len()) }
    }
}

impl Inner {
    /// Returns the range of a shared or interned string, or `None` for the variants that have no range.
    fn range_mut(&mut self) -> Option<&mut TaggedRange> {
        // SAFETY: The discriminant selects the initialized variant.
        unsafe {
            match self.get_union_type() {
                UnionType::Shared => Some(&mut self.shared.range),
                UnionType::InternedFixedSize | UnionType::InternedGenericMap => Some(&mut self.interned.range),
                _ => None,
            }
        }
    }

    /// Returns a view of `value`, with an independent reference to its owner when needed.
    ///
    /// # Panics
    ///
    /// Panics if `value` isn't a slice of `self.as_str()`. Only `MetaString` calls this function, with slices of its
    /// own text, so a foreign slice is a bug.
    fn view(&self, value: &str) -> Self {
        let owner = self.as_str();
        // A slice that starts before the owner wraps to a huge offset, which fails the bounds check below.
        let start = value.as_ptr().addr().wrapping_sub(owner.as_ptr().addr());
        // Re-slicing the owner checks the bounds and the character boundaries. A slice at the same address and with
        // the same length is the same text.
        let Some(value) = owner.get(start..).and_then(|rest| rest.get(..value.len())) else {
            panic!("`Inner::view` received a slice that is not part of this string");
        };

        if value.is_empty() {
            return Self::empty();
        }

        let kind = self.get_union_type();
        if kind == UnionType::Static {
            // SAFETY: The discriminant selects the static variant.
            let owner: &'static str = unsafe { self.static_.value };
            return Self::static_str(&owner[start..start + value.len()]);
        }

        if let Some(inlined) = Self::try_inlined(value) {
            return inlined;
        }

        if kind == UnionType::Owned {
            return Self::shared(Arc::from(value));
        }

        // A clone keeps the current range. This also keeps a view of an owner larger than the range limit shared,
        // because the full range of such an owner can't be packed.
        if value.len() == owner.len() {
            return self.clone();
        }

        let mut result = self.clone();
        let range = result
            .range_mut()
            .expect("only shared and interned strings reach this point");
        match range.with_range(range.start() + start, value.len()) {
            Some(composed) => {
                *range = composed;
                result
            }
            // Keep the full string size domain. Only the compact, allocation-free view has a range limit.
            None => Self::shared(Arc::from(value)),
        }
    }
}

impl MetaString {
    fn view(&self, value: &str) -> Self {
        Self {
            inner: self.inner.view(value),
        }
    }

    /// Converts owned storage to shared storage so subsequent views and clones can reuse it.
    ///
    /// An owned string is inlined if it fits. Otherwise, it is copied once into an `Arc<str>`. Other variants keep
    /// their storage. This method requires exclusive access because existing borrowed slices must not outlive the
    /// original allocation.
    pub fn make_shared(&mut self) {
        if self.inner.get_union_type().is_owned() {
            let owned = mem::replace(&mut self.inner, Inner::empty()).into_owned();
            self.inner = Inner::try_inlined(&owned).unwrap_or_else(|| Inner::shared(Arc::from(owned)));
        }
    }

    /// Consumes this string and makes its storage cheap to clone and slice.
    ///
    /// See [`Self::make_shared`] for allocation behavior.
    pub fn into_shared(mut self) -> Self {
        self.make_shared();
        self
    }

    /// Returns an independently owned view of a byte range, or `None` if the range is invalid.
    ///
    /// The bounds must be ordered, within the current string, and on UTF-8 character boundaries. All string range
    /// forms are supported, including inclusive and open bounds.
    ///
    /// Static strings are sliced directly. Other short results are inlined. Shared and interned strings retain
    /// their original owner and store an absolute offset and length, each smaller than 256 MiB. If either field
    /// exceeds that limit, or the source is owned, only the selected bytes are copied into an `Arc<str>`.
    /// Call [`Self::make_shared`] first to share an owned source across multiple views.
    ///
    /// A view can outlive this string, but it retains the entire backing allocation or interned entry. A retained
    /// interned entry also uses capacity in its interner, which can make later interning fall back to allocation. Use
    /// [`Self::into_owned`] to detach the visible text. To borrow without retaining storage, use `self.as_ref().get`.
    ///
    /// # Examples
    ///
    /// ```
    /// use stringtheory::MetaString;
    ///
    /// let text = MetaString::from(String::from("prefix:abcdefghijklmnopqrstuvwxyz:suffix")).into_shared();
    /// let middle = text.get(7..33).unwrap();
    /// drop(text);
    /// assert_eq!(middle, "abcdefghijklmnopqrstuvwxyz");
    /// assert!(middle.get(..usize::MAX).is_none());
    /// ```
    pub fn get<I>(&self, index: I) -> Option<Self>
    where
        I: SliceIndex<str, Output = str>,
    {
        let value = self.as_ref().get(index)?;
        Some(self.view(value))
    }

    /// Removes one matching prefix and returns the remaining text as a view.
    ///
    /// Returns `None` if the prefix does not match. See [`Self::get`] for allocation and retention behavior.
    pub fn strip_prefix<P>(&self, prefix: P) -> Option<Self>
    where
        P: StringPattern,
    {
        let value = prefix.strip_prefix_of(self.as_ref())?;
        Some(self.view(value))
    }

    /// Removes one matching suffix and returns the remaining text as a view.
    ///
    /// Returns `None` if the suffix does not match. See [`Self::get`] for allocation and retention behavior.
    pub fn strip_suffix<P>(&self, suffix: P) -> Option<Self>
    where
        P: StringPattern,
    {
        let value = suffix.strip_suffix_of(self.as_ref())?;
        Some(self.view(value))
    }

    /// Returns a view without leading or trailing ASCII whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_ascii(&self) -> Self {
        self.view(self.as_ref().trim_ascii())
    }

    /// Returns a view without leading ASCII whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_ascii_start(&self) -> Self {
        self.view(self.as_ref().trim_ascii_start())
    }

    /// Returns a view without trailing ASCII whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_ascii_end(&self) -> Self {
        self.view(self.as_ref().trim_ascii_end())
    }

    /// Returns a view without leading or trailing Unicode whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim(&self) -> Self {
        self.view(self.as_ref().trim())
    }

    /// Returns a view without leading Unicode whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_start(&self) -> Self {
        self.view(self.as_ref().trim_start())
    }

    /// Returns a view without trailing Unicode whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_end(&self) -> Self {
        self.view(self.as_ref().trim_end())
    }
}

#[cfg(test)]
mod tests;
