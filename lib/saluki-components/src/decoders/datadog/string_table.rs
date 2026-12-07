//! Decode-time string table for the v1.0 APM trace wire format.

use std::sync::Arc;

use hashbrown::{hash_table::Entry, HashTable};
use saluki_common::{collections::FastHashMap, hash::hash_single_fast};
use stringtheory::MetaString;

use super::error::DecodeError;
use super::read::{repair_utf8, ResolvedBytes};

/// A growing table of strings referenced by index within a single tracer payload.
///
/// The v1.0 wire format deduplicates strings: the first time a string appears it is serialized as a
/// literal and appended here; later occurrences are `uint32` indices into this table. Index 0 is
/// always the empty string.
///
/// This is a decode-time-only structure. String references are resolved to owned [`MetaString`]
/// values as the payload is decoded, so the table is not retained in the decoded output. Each resolution is charged
/// to the payload's [`ResolvedBytes`] budget.
pub struct StringTable {
    strings: Vec<MetaString>,
    /// Index of each string sent as valid UTF-8, hashed by its text.
    ///
    /// The table holds only the indexes, and compares a candidate with the string at its index, so that no string is
    /// stored twice.
    indexes: HashTable<u32>,
    /// Index of each string sent with invalid UTF-8, by the bytes sent: two can repair to the same text.
    repaired: FastHashMap<Box<[u8]>, u32>,
    resolved: ResolvedBytes,
}

impl StringTable {
    /// Creates a new string table, seeded with the empty string at index 0, for a payload of `payload_len` bytes.
    ///
    /// The payload's references may resolve to `resolved_bytes_per_payload_byte` bytes for each of its bytes; see
    /// [`ResolvedBytes`].
    pub fn new(payload_len: usize, resolved_bytes_per_payload_byte: usize) -> Self {
        let mut indexes = HashTable::new();
        indexes.insert_unique(hash_text(""), 0, |_| hash_text(""));
        Self {
            strings: vec![MetaString::empty()],
            indexes,
            repaired: FastHashMap::default(),
            resolved: ResolvedBytes::for_payload(payload_len, resolved_bytes_per_payload_byte),
        }
    }

    /// Adds a string, sent as `raw`, to the table and returns its index.
    ///
    /// As in the trace-agent, a streaming string that the table already holds keeps its index. An encoder sends each
    /// string as a literal only once. A payload that sends a string again, or sends the empty string, must not shift
    /// the indexes of later strings. The table tells strings apart by the bytes sent, as the trace-agent does. It
    /// repairs invalid UTF-8 (see [`repair_utf8`](super::read::repair_utf8)).
    pub fn add(&mut self, raw: &[u8]) -> u32 {
        let text = simdutf8::basic::from_utf8(raw).ok();
        let existing = match text {
            Some(text) => self
                .indexes
                .find(hash_text(text), |&index| self.strings[index as usize] == text),
            None => self.repaired.get(raw),
        };
        match existing {
            Some(index) => *index,
            None => self.push(raw, text),
        }
    }

    /// Appends a string, sent as `raw`, to the table and returns its index, even if the table already holds it.
    ///
    /// As in the trace-agent, for the string table field: a duplicate takes an index of its own, and a later
    /// [`add`](Self::add) of the same string returns the index added last.
    pub fn add_unchecked(&mut self, raw: &[u8]) -> u32 {
        self.push(raw, simdutf8::basic::from_utf8(raw).ok())
    }

    /// Appends `raw`, whose text is `text` if it's valid UTF-8, and indexes it.
    ///
    /// A string too long to inline gets one shared allocation, so that every reference to it shares it: cloning an
    /// owned [`MetaString`] copies it.
    fn push(&mut self, raw: &[u8], text: Option<&str>) -> u32 {
        let index = self.strings.len() as u32;
        let value = match text {
            Some(text) => {
                let strings = &self.strings;
                let hash = hash_text(text);
                match self.indexes.entry(
                    hash,
                    |&existing| strings[existing as usize] == text,
                    |&existing| hash_text(&strings[existing as usize]),
                ) {
                    // A duplicate from the string table field: later references to the string take the new index.
                    Entry::Occupied(mut entry) => *entry.get_mut() = index,
                    Entry::Vacant(entry) => {
                        entry.insert(index);
                    }
                }
                shared(text)
            }
            None => {
                self.repaired.insert(raw.into(), index);
                shared(&repair_utf8(raw))
            }
        };
        self.strings.push(value);
        index
    }

    /// Resolves an index to its string.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::UnseenStringIndex`] if the index is out of range, or
    /// [`DecodeError::ResolvedStringsTooLarge`] if the payload's references have resolved to too many bytes.
    pub fn get(&self, index: u32) -> Result<MetaString, DecodeError> {
        let value = self.strings.get(index as usize).ok_or(DecodeError::UnseenStringIndex {
            index,
            len: self.strings.len(),
        })?;
        self.resolved.charge(value.len())?;
        Ok(value.clone())
    }

    /// Returns the payload's resolved-bytes budget.
    pub fn resolved(&self) -> &ResolvedBytes {
        &self.resolved
    }

    /// Returns the number of strings currently in the table.
    pub fn len(&self) -> usize {
        self.strings.len()
    }
}

/// Hashes the text of a string for [`StringTable::indexes`].
fn hash_text(text: &str) -> u64 {
    hash_single_fast(text)
}

/// Returns `s` inlined, or else in one shared allocation.
fn shared(s: &str) -> MetaString {
    MetaString::try_inline(s).unwrap_or_else(|| MetaString::from(Arc::<str>::from(s)))
}
