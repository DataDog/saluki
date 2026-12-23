use std::hash::{Hash as _, Hasher as _};

use saluki_common::{
    collections::PrehashedHashSet,
    hash::{get_fast_hasher, hash_single_fast},
};

/// Hashes a metric context.
///
/// Takes a metric name, an iterator of tags, and an iterator of origin tags, and returns a tuple containing a unique
/// hash key for the overall context, and a unique hash key for the non-origin tags by themselves.
///
/// All tags are hashed in an order-oblivious (XOR) manner, which allows tags to be hashed in any order while still
/// resulting in the same overall hash. This function is _not_ oblivious to the actual tag values themselves, though, so
/// differences such as case (lower vs upper) or leading/trailing whitespace will influence the resulting hash.
///
/// The overall hash covers the union of both tag sets. It counts each tag once, and doesn't depend on which set holds a
/// tag.
///
/// This function allocates a hash set in order to track which tags have already been hashed, so it's preferable to
/// allocate a single [`PrehashedHashSet`] and use it with [`hash_context_with_host_and_seen`] in order to amortize the
/// cost of allocating the hash set.
///
/// Returns a hash that uniquely identifies the combination of name and all tags of the value.
pub fn hash_context<I, I2, T, T2>(name: &str, tags: I, origin_tags: I2) -> (ContextKey, TagSetKey)
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
    I2: IntoIterator<Item = T2>,
    T2: AsRef<str>,
{
    let mut seen = PrehashedHashSet::default();
    hash_context_with_host_and_seen(name, None, tags, origin_tags, &mut seen)
}

/// Hashes a metric context with an explicit host dimension, using a provided set to track duplicate tags.
///
/// Takes a metric name, optional host, an iterator of tags, and an iterator of origin tags, and returns a tuple
/// containing a unique hash key for the overall context, and a unique hash key for the non-origin tags by themselves.
/// The host is considered part of overall context identity, but not part of the non-origin tag set.
///
/// All tags are hashed in an order-oblivious (XOR) manner, which allows tags to be hashed in any order while still
/// resulting in the same overall hash. This function is _not_ oblivious to the actual tag values themselves, though, so
/// differences such as case (lower vs upper) or leading/trailing whitespace will influence the resulting hash. The host
/// and metric name are order-dependent scalar context fields, not tags.
///
/// The overall hash covers the union of both tag sets. It counts each tag once, and doesn't depend on which set holds a
/// tag.
///
/// This function requires the caller to provide the hash set used for tracking duplicates, and is more efficient than
/// `hash_context` which allocates a new hash set each time.
///
/// Returns a hash that uniquely identifies the combination of name, host, and all tags of the value. An unset host
/// and an explicitly empty host are distinct contexts.
pub fn hash_context_with_host<I, I2, T, T2>(
    name: &str, host: Option<&str>, tags: I, origin_tags: I2,
) -> (ContextKey, TagSetKey)
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
    I2: IntoIterator<Item = T2>,
    T2: AsRef<str>,
{
    let mut seen = PrehashedHashSet::default();
    hash_context_with_host_and_seen(name, host, tags, origin_tags, &mut seen)
}

pub(super) fn hash_context_with_host_and_seen<I, I2, T, T2>(
    name: &str, host: Option<&str>, tags: I, origin_tags: I2, seen: &mut PrehashedHashSet<u64>,
) -> (ContextKey, TagSetKey)
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
    I2: IntoIterator<Item = T2>,
    T2: AsRef<str>,
{
    seen.clear();

    let mut hasher = get_fast_hasher();

    // Hash the metric name and host.
    name.hash(&mut hasher);
    host.hash(&mut hasher);

    // Hash the metric tags individually and XOR their hashes together, which allows us to be order-oblivious:
    let mut combined_tags_hash = 0;

    for tag in tags {
        let tag_hash = hash_single_fast(tag.as_ref());

        // If we've already seen this tag before, skip combining it again.
        if !seen.insert(tag_hash) {
            continue;
        }

        combined_tags_hash ^= tag_hash;
    }

    // Add each origin tag that isn't also a metric tag. Both sets go out as one deduplicated set, so the key covers
    // their union, and doesn't depend on which set holds a tag.
    let mut combined_all_tags_hash = combined_tags_hash;

    for tag in origin_tags {
        let tag_hash = hash_single_fast(tag.as_ref());

        if !seen.insert(tag_hash) {
            continue;
        }

        combined_all_tags_hash ^= tag_hash;
    }

    hasher.write_u64(combined_all_tags_hash);

    let context_key = ContextKey { hash: hasher.finish() };
    let tagset_key = TagSetKey {
        hash: combined_tags_hash,
    };

    (context_key, tagset_key)
}

/// A compact hash key that identifies a metric context.
///
/// The key is process-local and collision-prone by nature because it stores a 64-bit hash.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ContextKey {
    hash: u64,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TagSetKey {
    hash: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(tags: &[&str], origin_tags: &[&str]) -> (ContextKey, TagSetKey) {
        hash_context("metric", tags, origin_tags)
    }

    #[test]
    fn context_key_covers_the_union_of_metric_and_origin_tags() {
        // Each split holds the same two tags, so each one is the same series.
        let expected = keys(&["env:prod", "cluster:a"], &[]).0;
        let splits: [(&[&str], &[&str]); 5] = [
            (&[], &["env:prod", "cluster:a"]),
            (&["env:prod"], &["cluster:a"]),
            (&["cluster:a"], &["env:prod"]),
            (&["env:prod", "cluster:a"], &["cluster:a"]),
            (&["env:prod"], &["cluster:a", "env:prod", "cluster:a"]),
        ];
        for (tags, origin_tags) in splits {
            assert_eq!(
                keys(tags, origin_tags).0,
                expected,
                "tags={tags:?} origin_tags={origin_tags:?}"
            );
        }

        assert_ne!(keys(&["env:prod"], &[]).0, expected);
        assert_ne!(keys(&["env:prod"], &["env:prod"]).0, expected);
        assert_ne!(keys(&["env:prod"], &["cluster:b"]).0, expected);
    }

    #[test]
    fn tag_set_key_covers_only_the_metric_tags() {
        // The tag set cache stores the metric tags alone, so the origin tags must not change its key.
        let expected = keys(&["env:prod"], &[]).1;
        assert_eq!(keys(&["env:prod"], &["cluster:a", "env:prod"]).1, expected);
        assert_ne!(keys(&[], &["env:prod"]).1, expected);
    }
}
