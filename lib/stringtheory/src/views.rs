use std::{mem, slice::SliceIndex, sync::Arc};

use super::{Inner, MetaString, StringPattern, Tag, UnionType};

const RANGE_BITS: u32 = 28;
const RANGE_MASK: usize = (1 << RANGE_BITS) - 1;
const TAG_SHIFT: u32 = RANGE_BITS * 2;
const TAG_MASK: usize = usize::MAX << TAG_SHIFT;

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
        self.0 & RANGE_MASK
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
        let len = (self.0 >> RANGE_BITS) & RANGE_MASK;
        // SAFETY: Only `Inner::view` creates partial ranges, from valid subslices of this owner. Both fields are
        // bounded to 28 bits, so their sum cannot overflow on a supported platform.
        unsafe { owner.get_unchecked(start..start + len) }
    }
}

impl Inner {
    /// Returns a view of `value`, with an independent reference to its owner when needed.
    ///
    /// # Safety
    ///
    /// Unless empty, `value` must be a subslice of `self.as_str()`, including its pointer provenance and UTF-8
    /// boundaries.
    unsafe fn view(&self, value: &str) -> Self {
        if value.is_empty() {
            return Self::empty();
        }

        let kind = self.get_union_type();
        let offset = value.as_ptr().addr() - self.as_str().as_ptr().addr();
        if kind == UnionType::Static {
            // SAFETY: The tag selects the static variant. The caller supplies a valid subslice of its value.
            let value = unsafe { self.static_.value.get_unchecked(offset..offset + value.len()) };
            return Self::static_str(value);
        }

        if let Some(inlined) = Self::try_inlined(value) {
            return inlined;
        }

        if kind == UnionType::Owned {
            return Self::shared(Arc::from(value));
        }

        if value.len() == self.as_str().len() {
            return self.clone();
        }

        // SAFETY: The tag selects the initialized shared or interned variant. Empty and inline strings cannot reach
        // this point because the result is non-empty and too long to inline.
        let current_range = unsafe {
            match kind {
                UnionType::Shared => self.shared.range,
                UnionType::InternedFixedSize | UnionType::InternedGenericMap => self.interned.range,
                _ => unreachable!(),
            }
        };
        let range = current_range
            .start()
            .checked_add(offset)
            .and_then(|start| current_range.with_range(start, value.len()));
        let Some(range) = range else {
            // Keep the full string size domain. Only the compact, allocation-free view has a range limit.
            return Self::shared(Arc::from(value));
        };

        let mut result = self.clone();
        // SAFETY: Cloning preserves the variant and retains its original owner. The composed range describes the
        // valid subslice provided by the caller, relative to that owner.
        unsafe {
            match kind {
                UnionType::Shared => (*result.shared).range = range,
                UnionType::InternedFixedSize | UnionType::InternedGenericMap => (*result.interned).range = range,
                _ => unreachable!(),
            }
        }
        result
    }
}

impl MetaString {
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
    /// A view can outlive this string, but it retains the entire backing allocation or interned entry. Use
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
        // SAFETY: `str::get` returns a valid subslice of this string.
        Some(Self {
            inner: unsafe { self.inner.view(value) },
        })
    }

    /// Returns an independently owned view of a byte range without checking the bounds.
    ///
    /// The storage and allocation behavior is the same as [`Self::get`].
    ///
    /// # Safety
    ///
    /// The range must be ordered, within the current string, and on UTF-8 character boundaries. Violating these
    /// requirements causes undefined behavior, even if the returned string is not used.
    pub unsafe fn get_unchecked<I>(&self, index: I) -> Self
    where
        I: SliceIndex<str, Output = str>,
    {
        // SAFETY: The caller guarantees a valid string range.
        let value = unsafe { self.as_ref().get_unchecked(index) };
        // SAFETY: The range above produces a subslice of this string.
        Self {
            inner: unsafe { self.inner.view(value) },
        }
    }

    /// Removes one matching prefix and returns the remaining text as a view.
    ///
    /// Returns `None` if the prefix does not match. See [`Self::get`] for allocation and retention behavior.
    pub fn strip_prefix<P>(&self, prefix: P) -> Option<Self>
    where
        P: StringPattern,
    {
        let value = prefix.strip_prefix_of(self.as_ref())?;
        // SAFETY: The sealed pattern implementations delegate to `str::strip_prefix`, which returns a subslice.
        Some(Self {
            inner: unsafe { self.inner.view(value) },
        })
    }

    /// Removes one matching suffix and returns the remaining text as a view.
    ///
    /// Returns `None` if the suffix does not match. See [`Self::get`] for allocation and retention behavior.
    pub fn strip_suffix<P>(&self, suffix: P) -> Option<Self>
    where
        P: StringPattern,
    {
        let value = suffix.strip_suffix_of(self.as_ref())?;
        // SAFETY: The sealed pattern implementations delegate to `str::strip_suffix`, which returns a subslice.
        Some(Self {
            inner: unsafe { self.inner.view(value) },
        })
    }

    /// Returns a view without leading or trailing ASCII whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_ascii(&self) -> Self {
        // SAFETY: `str::trim_ascii` returns a valid subslice of this string.
        Self {
            inner: unsafe { self.inner.view(self.as_ref().trim_ascii()) },
        }
    }

    /// Returns a view without leading ASCII whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_ascii_start(&self) -> Self {
        // SAFETY: `str::trim_ascii_start` returns a valid subslice of this string.
        Self {
            inner: unsafe { self.inner.view(self.as_ref().trim_ascii_start()) },
        }
    }

    /// Returns a view without trailing ASCII whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_ascii_end(&self) -> Self {
        // SAFETY: `str::trim_ascii_end` returns a valid subslice of this string.
        Self {
            inner: unsafe { self.inner.view(self.as_ref().trim_ascii_end()) },
        }
    }

    /// Returns a view without leading or trailing Unicode whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim(&self) -> Self {
        // SAFETY: `str::trim` returns a valid subslice of this string.
        Self {
            inner: unsafe { self.inner.view(self.as_ref().trim()) },
        }
    }

    /// Returns a view without leading Unicode whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_start(&self) -> Self {
        // SAFETY: `str::trim_start` returns a valid subslice of this string.
        Self {
            inner: unsafe { self.inner.view(self.as_ref().trim_start()) },
        }
    }

    /// Returns a view without trailing Unicode whitespace.
    ///
    /// See [`Self::get`] for allocation and retention behavior.
    pub fn trim_end(&self) -> Self {
        // SAFETY: `str::trim_end` returns a valid subslice of this string.
        Self {
            inner: unsafe { self.inner.view(self.as_ref().trim_end()) },
        }
    }
}

#[cfg(test)]
mod tests;
