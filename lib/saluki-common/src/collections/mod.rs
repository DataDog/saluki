use crate::hash::{FastBuildHasher, NoopU64BuildHasher};

mod bitset;
pub use self::bitset::ContiguousBitSet;

/// Error returned when a prefix table cannot be prepared for [`find_matching_prefix`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrefixTableError {
    /// An entry has an empty prefix.
    EmptyPrefix,

    /// Two entries have prefixes where the first is a prefix of (or equal to) the second.
    OverlappingPrefixes {
        /// Shorter (or equal) prefix that shadows `longer`.
        shorter: String,

        /// Prefix that starts with `shorter`.
        longer: String,
    },
}

/// Sorts `entries` lexicographically by prefix and validates that every prefix is non-empty and no
/// two prefixes overlap.
///
/// The resulting slice satisfies the preconditions of [`find_matching_prefix`].
pub fn sort_and_validate_non_overlapping_prefixes<T>(
    entries: &mut [T], prefix: impl Fn(&T) -> &str,
) -> Result<(), PrefixTableError> {
    if entries.iter().any(|entry| prefix(entry).is_empty()) {
        return Err(PrefixTableError::EmptyPrefix);
    }

    entries.sort_unstable_by(|left, right| prefix(left).cmp(prefix(right)));
    for pair in entries.windows(2) {
        let [left, right] = pair else {
            unreachable!("a two-entry window must contain two entries");
        };
        let left_prefix = prefix(left);
        let right_prefix = prefix(right);
        if right_prefix.starts_with(left_prefix) {
            return Err(PrefixTableError::OverlappingPrefixes {
                shorter: left_prefix.to_string(),
                longer: right_prefix.to_string(),
            });
        }
    }

    Ok(())
}

/// Finds the entry whose prefix matches `value` in a sorted, non-overlapping prefix table.
///
/// `entries` must be sorted lexicographically by the prefix returned from `prefix`. Distinct
/// prefixes must not overlap. Under those conditions, a matching prefix is either an exact match
/// for `value` or the entry immediately before its insertion point.
pub fn find_matching_prefix<'a, T>(entries: &'a [T], value: &str, prefix: impl Fn(&T) -> &str) -> Option<&'a T> {
    match entries.binary_search_by(|candidate| prefix(candidate).cmp(value)) {
        Ok(index) => Some(&entries[index]),
        Err(index) if index > 0 && value.starts_with(prefix(&entries[index - 1])) => Some(&entries[index - 1]),
        _ => None,
    }
}

/// A hash set based on the standard library's ([`HashSet`][std::collections::HashSet]) using [`FastHasher`][crate::hash::FastHasher].
pub type FastHashSet<T> = std::collections::HashSet<T, FastBuildHasher>;

/// A hash map based on the standard library's ([`HashMap`][std::collections::HashMap]) using [`FastHasher`][crate::hash::FastHasher].
pub type FastHashMap<K, V> = std::collections::HashMap<K, V, FastBuildHasher>;

/// A concurrent hash set based on `papaya` ([`HashSet`][papaya::HashSet]) using [`FastHasher`][crate::hash::FastHasher].
pub type FastConcurrentHashSet<T> = papaya::HashSet<T, FastBuildHasher>;

/// A concurrent hash map based on `papaya` ([`HashMap`][papaya::HashMap]) using [`FastHasher`][crate::hash::FastHasher].
pub type FastConcurrentHashMap<K, V> = papaya::HashMap<K, V, FastBuildHasher>;

/// A hash map with stable insertion order based on `indexmap` ([`IndexMap`][indexmap::IndexMap]) using [`FastHasher`][crate::hash::FastHasher].
pub type FastIndexMap<K, V> = indexmap::IndexMap<K, V, FastBuildHasher>;

/// A hash set with stable insertion order based on `indexset` ([`IndexSet`][indexmap::IndexSet]) using [`FastHasher`][crate::hash::FastHasher].
pub type FastIndexSet<K> = indexmap::IndexSet<K, FastBuildHasher>;

/// A hash set based on the standard library's ([`HashSet`][std::collections::HashSet]) using [`NoopU64Hasher`][crate::hash::NoopU64Hasher].
///
/// This is only suitable for `u64` values, or values which only wrap over a `u64` value. See
/// [`NoopU64Hasher`][crate::hash::NoopU64Hasher] for more details.
pub type PrehashedHashSet<T> = std::collections::HashSet<T, NoopU64BuildHasher>;

/// A hash map based on the standard library's ([`HashMap`][std::collections::HashMap]) using [`NoopU64Hasher`][crate::hash::NoopU64Hasher].
///
/// This is only suitable when using `u64` for the key type, or another type which only wraps over a `u64` value. See
/// [`NoopU64Hasher`][crate::hash::NoopU64Hasher] for more details.
pub type PrehashedHashMap<K, V> = std::collections::HashMap<K, V, NoopU64BuildHasher>;

#[cfg(test)]
mod tests {
    use super::{find_matching_prefix, sort_and_validate_non_overlapping_prefixes, PrefixTableError};

    #[test]
    fn sorts_and_validates_non_overlapping_prefixes() {
        let mut prefixes = ["zulu.", "alpha.", "middle."];
        assert_eq!(
            sort_and_validate_non_overlapping_prefixes(&mut prefixes, |prefix| *prefix),
            Ok(())
        );
        assert_eq!(prefixes, ["alpha.", "middle.", "zulu."]);

        let mut empty = ["alpha.", ""];
        assert_eq!(
            sort_and_validate_non_overlapping_prefixes(&mut empty, |prefix| *prefix),
            Err(PrefixTableError::EmptyPrefix)
        );

        let mut overlapping = ["requests.api.", "requests."];
        assert_eq!(
            sort_and_validate_non_overlapping_prefixes(&mut overlapping, |prefix| *prefix),
            Err(PrefixTableError::OverlappingPrefixes {
                shorter: "requests.".to_string(),
                longer: "requests.api.".to_string(),
            })
        );

        let mut duplicate = ["dup.", "dup."];
        assert_eq!(
            sort_and_validate_non_overlapping_prefixes(&mut duplicate, |prefix| *prefix),
            Err(PrefixTableError::OverlappingPrefixes {
                shorter: "dup.".to_string(),
                longer: "dup.".to_string(),
            })
        );
    }

    #[test]
    fn finds_a_prefix_or_reports_a_miss() {
        let prefixes = ["alpha.", "middle.", "zulu."];

        assert_eq!(
            find_matching_prefix(&prefixes, "middle.requests", |prefix| *prefix),
            Some(&"middle.")
        );
        assert_eq!(
            find_matching_prefix(&prefixes, "zulu.", |prefix| *prefix),
            Some(&"zulu.")
        );
        assert_eq!(
            find_matching_prefix(&prefixes, "between.requests", |prefix| *prefix),
            None
        );
        assert_eq!(find_matching_prefix(&prefixes, "aardvark", |prefix| *prefix), None);
    }
}
