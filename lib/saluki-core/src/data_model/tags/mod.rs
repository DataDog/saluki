//! Metric tags.

use std::{fmt, hash, ops::Deref};

use serde::{Deserialize, Serialize};
use stringtheory::{CheapMetaString, MetaString};

mod raw;
pub use self::raw::RawTags;

mod tagset;
pub(crate) use self::tagset::TagSetIter;
pub use self::tagset::{SharedTagSet, TagSet};

/// A metric tag.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct Tag(MetaString);

impl Tag {
    /// Creates a new, empty tag.
    pub const fn empty() -> Self {
        Self(MetaString::empty())
    }

    /// Creates a new tag from a static string.
    pub const fn from_static(s: &'static str) -> Self {
        Self(MetaString::from_static(s))
    }

    /// Returns `true` if the tag is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the length of the tag, in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns a reference to the entire underlying tag string.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Gets the name of the tag.
    ///
    /// For bare tags (for example, `production`), this is simply the tag value itself. For key/value-style tags (for example,
    /// `service:web`), this is the key part of the tag, or `service` based on the example.
    pub fn name(&self) -> &str {
        let s = self.0.deref();
        match s.split_once(':') {
            Some((name, _)) => name,
            None => s,
        }
    }

    /// Gets the value of the tag.
    ///
    /// For bare tags (for example, `production`), this always returns `None`. For key/value-style tags (for example, `service:web`),
    /// this is the value part of the tag, or `web` based on the example.
    pub fn value(&self) -> Option<&str> {
        self.0.deref().split_once(':').map(|(_, value)| value)
    }

    /// Returns a borrowed version of the tag.
    pub fn as_borrowed(&self) -> BorrowedTag<'_> {
        BorrowedTag::from(self.0.deref())
    }

    /// Consumes the tag and returns the inner `MetaString`.
    pub fn into_inner(self) -> MetaString {
        self.0
    }
}

impl PartialEq<str> for Tag {
    fn eq(&self, other: &str) -> bool {
        self.0.deref() == other
    }
}

impl hash::Hash for Tag {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl fmt::Display for Tag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl<T> From<T> for Tag
where
    T: Into<MetaString>,
{
    fn from(s: T) -> Self {
        Self(s.into())
    }
}

impl AsRef<str> for Tag {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl CheapMetaString for Tag {
    fn try_cheap_clone(&self) -> Option<MetaString> {
        if self.0.is_cheaply_cloneable() {
            Some(self.0.clone())
        } else {
            None
        }
    }
}

/// A borrowed metric tag.
#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct BorrowedTag<'a> {
    raw: &'a str,
    separator: Option<usize>,
}

impl<'a> BorrowedTag<'a> {
    /// Returns `true` if the tag is empty.
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// Returns the length of the tag, in bytes.
    pub fn len(&self) -> usize {
        self.raw.len()
    }

    /// Gets the name of the tag.
    ///
    /// For bare tags (for example, `production`), this is simply the tag value itself. For key/value-style tags (for example,
    /// `service:web`), this is the key part of the tag, or `service` based on the example.
    pub fn name(&self) -> &'a str {
        match self.separator {
            Some(idx) => &self.raw[..idx],
            None => self.raw,
        }
    }

    /// Gets the value of the tag.
    ///
    /// For bare tags (for example, `production`), this always returns `None`. For key/value-style tags (for example, `service:web`),
    /// this is the value part of the tag, or `web` based on the example.
    pub fn value(&self) -> Option<&'a str> {
        match self.separator {
            Some(idx) => Some(&self.raw[idx + 1..]),
            None => None,
        }
    }

    /// Gets the name and value of the tag.
    ///
    /// For bare tags (for example, `production`), this always returns `(Some(...), None)`.
    pub fn name_and_value(&self) -> (&'a str, Option<&'a str>) {
        match self.separator {
            Some(idx) => (&self.raw[..idx], Some(&self.raw[idx + 1..])),
            None => (self.raw, None),
        }
    }

    /// Consumes this borrowed tag and returns an owned version of the raw tag.
    pub fn into_string(self) -> MetaString {
        self.raw.into()
    }
}

impl<'a> From<&'a str> for BorrowedTag<'a> {
    fn from(s: &'a str) -> Self {
        let separator = memchr::memchr(b':', s.as_bytes());
        Self { raw: s, separator }
    }
}

impl AsRef<str> for BorrowedTag<'_> {
    fn as_ref(&self) -> &str {
        self.raw
    }
}

impl hash::Hash for BorrowedTag<'_> {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        self.raw.hash(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_tag_splits_name_and_value() {
        // (raw, expected name, expected value)
        let cases: &[(&str, &str, Option<&str>)] = &[
            // Key/value tag: split on the first colon.
            ("service:web", "service", Some("web")),
            // Bare tag: the whole string is the name, and there is no value.
            ("device", "device", None),
            // Empty value: the value is present but empty.
            ("device:", "device", Some("")),
            // Multiple colons: only the first colon splits; the rest stays in the value.
            ("a:b:c", "a", Some("b:c")),
            ("ñ:値:x", "ñ", Some("値:x")),
            // Leading colon: empty name, value is the remainder.
            (":foo", "", Some("foo")),
            // Just a colon: empty name and empty value.
            (":", "", Some("")),
            // Empty string: empty name, no value.
            ("", "", None),
        ];

        for (raw, name, value) in cases {
            let borrowed = BorrowedTag::from(*raw);
            assert_eq!(borrowed.as_ref(), *raw, "raw text for {raw:?}");
            assert_eq!(borrowed.name(), *name, "name for {raw:?}");
            assert_eq!(borrowed.value(), *value, "value for {raw:?}");
            assert_eq!(borrowed.name_and_value(), (*name, *value), "name_and_value for {raw:?}");

            // `Tag` re-implements the same split independently (via `split_once`), so the two must
            // agree on every input.
            let owned = Tag::from(*raw);
            assert_eq!(owned.as_str(), *raw, "Tag::as_str for {raw:?}");
            assert_eq!(owned.name(), *name, "Tag::name for {raw:?}");
            assert_eq!(owned.value(), *value, "Tag::value for {raw:?}");
        }
    }

    #[test]
    fn borrowed_tag_is_empty_and_len() {
        let empty = BorrowedTag::from("");
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);

        let tag = BorrowedTag::from("service:web");
        assert!(!tag.is_empty());
        assert_eq!(tag.len(), "service:web".len());
    }

    #[test]
    fn deduplicates_borrowed_tag_strings() {
        use saluki_common::iter::ReusableDeduplicator;

        let owned = [Tag::from("a:1"), Tag::from("b:2")];
        let tags = ["a:1", owned[1].as_str(), "a:1", owned[0].as_str(), "c", "a:2"];
        let mut deduplicator = ReusableDeduplicator::<str>::new();
        let unique: Vec<&str> = deduplicator.deduplicated(tags.into_iter()).collect();
        assert_eq!(unique, ["a:1", "b:2", "c", "a:2"]);
    }

    #[test]
    fn tag_display_renders_full_tag_string() {
        assert_eq!(Tag::from("service:web").to_string(), "service:web");
        assert_eq!(Tag::from("bare").to_string(), "bare");
    }
}
