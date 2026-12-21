//! Decode-time string table for the v1.0 APM trace wire format.

use hashbrown::{hash_table::Entry, HashTable};
use saluki_common::{collections::FastHashMap, hash::hash_single_fast};
use stringtheory::MetaString;

use super::error::DecodeError;
use super::read::{repair_utf8, shared, ResolvedBytes};

/// A growing table of strings referenced by index within a single tracer payload.
///
/// The v1.0 wire format deduplicates strings: the first time a string appears it is serialized as a
/// literal and appended here; later occurrences are `uint32` indices into this table. Index 0 is
/// always the empty string. A literal that the table already holds is an error.
///
/// This is a decode-time-only structure. String references are resolved to owned [`MetaString`]
/// values as the payload is decoded, so the table is not retained in the decoded output. Each resolution is charged
/// to the payload's [`ResolvedBytes`] budget.
pub struct StringTable {
    strings: Vec<MetaString>,
    /// Index of each string sent as valid UTF-8, hashed by its text.
    ///
    /// The table holds only the indexes, and compares a candidate with the string at its index, so that no string is
    /// stored twice. Repaired strings aren't here, so the first valid copy of a repaired string isn't a duplicate.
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

    /// Adds a streaming string, sent as `raw`, to the table and returns its index.
    ///
    /// Streaming-string indexes are positional, so an encoder sends each string as a literal only once. A string that
    /// the table already holds, the empty string included, would shift the indexes of all later strings, so it's an
    /// error. As in the trace-agent, the table tells strings apart by the bytes sent, and it repairs invalid UTF-8 (see
    /// [`repair_utf8`](super::read::repair_utf8)). Two strings that become equal only after repair aren't duplicates,
    /// and each takes its own index. This includes the first valid copy of a string whose first copy was repaired.
    ///
    /// A string too long to inline gets one shared allocation, so that every reference to it shares it: cloning an
    /// owned [`MetaString`] copies it.
    ///
    /// # Errors
    ///
    /// Returns [`DecodeError::DuplicateStreamingString`] if the table already holds a string sent as `raw`.
    pub fn add_streaming(&mut self, raw: &[u8]) -> Result<u32, DecodeError> {
        let index = self.strings.len() as u32;
        let value = match simdutf8::basic::from_utf8(raw) {
            Ok(text) => {
                let strings = &self.strings;
                match self.indexes.entry(
                    hash_text(text),
                    |&existing| strings[existing as usize] == text,
                    |&existing| hash_text(&strings[existing as usize]),
                ) {
                    Entry::Occupied(entry) => {
                        return Err(DecodeError::DuplicateStreamingString {
                            index,
                            first: *entry.get(),
                        })
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(index);
                    }
                }
                shared(text)
            }
            Err(_) => {
                if let Some(&first) = self.repaired.get(raw) {
                    return Err(DecodeError::DuplicateStreamingString { index, first });
                }
                self.repaired.insert(raw.into(), index);
                shared(&repair_utf8(raw))
            }
        };
        self.strings.push(value);
        Ok(index)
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
