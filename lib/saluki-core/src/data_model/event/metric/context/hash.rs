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
/// If a tag is seen more than once, it will be ignored and not included in the overall hash. This function allocates a
/// hash set in order to track which tags have already been hashed, so it's preferable to allocate a single
/// [`PrehashedHashSet`] and use it with [`hash_context_with_host_and_seen`] in order to amortize the cost of allocating
/// the hash set.
///
/// Returns a hash that uniquely identifies the combination of name, tags, and origin of the value.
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

/// Hashes a single tag string using the shared fast context tag hasher.
#[inline]
pub fn hash_tag_str(tag: &str) -> u64 {
    hash_single_fast(tag)
}

/// Computes a [`ContextKey`] from a name, optional host, and precomputed order-oblivious tag hashes.
#[inline]
pub fn hash_context_with_prehashed_tags(
    name: &str, host: Option<&str>, combined_tags_hash: u64, combined_origin_tags_hash: u64,
) -> ContextKey {
    let mut hasher = get_fast_hasher();
    name.hash(&mut hasher);
    host.hash(&mut hasher);
    hasher.write_u64(combined_tags_hash);
    hasher.write_u64(combined_origin_tags_hash);
    ContextKey { hash: hasher.finish() }
}

/// Computes the order-oblivious combined tag hash of `tags` merged with pre-hashed `extra_hashes`.
#[inline]
pub fn hash_tags_with_prehashed_extra<I, T>(tags: I, extra_hashes: &[u64]) -> u64
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    const STACK_CAP: usize = 16;

    let mut stack = [0u64; STACK_CAP];
    let mut len = 0usize;
    let mut combined = 0u64;
    let mut overflow: Option<PrehashedHashSet<u64>> = None;

    for tag in tags {
        let tag_hash = hash_single_fast(tag.as_ref());
        if let Some(seen) = overflow.as_mut() {
            if seen.insert(tag_hash) {
                combined ^= tag_hash;
            }
            continue;
        }
        if stack[..len].contains(&tag_hash) {
            continue;
        }
        if len < STACK_CAP {
            stack[len] = tag_hash;
            len += 1;
            combined ^= tag_hash;
        } else {
            let mut seen = PrehashedHashSet::with_capacity_and_hasher(STACK_CAP * 2, Default::default());
            seen.extend(stack.iter().copied());
            seen.insert(tag_hash);
            combined ^= tag_hash;
            overflow = Some(seen);
        }
    }

    for &tag_hash in extra_hashes {
        if let Some(seen) = overflow.as_mut() {
            if seen.insert(tag_hash) {
                combined ^= tag_hash;
            }
            continue;
        }
        if stack[..len].contains(&tag_hash) {
            continue;
        }
        if len < STACK_CAP {
            stack[len] = tag_hash;
            len += 1;
            combined ^= tag_hash;
        } else {
            let mut seen = PrehashedHashSet::with_capacity_and_hasher(STACK_CAP * 2, Default::default());
            seen.extend(stack.iter().copied());
            seen.insert(tag_hash);
            combined ^= tag_hash;
            overflow = Some(seen);
        }
    }

    combined
}

/// Hashes a metric context with an explicit host dimension.
///
/// Uses a stack-allocated deduplication array for up to 16 unique tags, spilling to a heap [`PrehashedHashSet`] only
/// when a tag set exceeds 16 unique tags.
pub fn hash_context_with_host<I, I2, T, T2>(
    name: &str, host: Option<&str>, tags: I, origin_tags: I2,
) -> (ContextKey, TagSetKey)
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
    I2: IntoIterator<Item = T2>,
    T2: AsRef<str>,
{
    let combined_tags_hash = hash_tags_with_prehashed_extra(tags, &[]);
    let combined_origin_tags_hash = hash_tags_with_prehashed_extra(origin_tags, &[]);
    let context_key = hash_context_with_prehashed_tags(name, host, combined_tags_hash, combined_origin_tags_hash);
    let tagset_key = TagSetKey {
        hash: combined_tags_hash,
    };

    (context_key, tagset_key)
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

    hasher.write_u64(combined_tags_hash);

    // Finally, hash the origin tags.
    //
    // We also hash these in an order-oblivious manner.
    seen.clear();
    let mut combined_origin_tags_hash = 0;

    for tag in origin_tags {
        let tag_hash = hash_single_fast(tag.as_ref());

        // If we've already seen this tag before, skip combining it again.
        if !seen.insert(tag_hash) {
            continue;
        }

        combined_origin_tags_hash ^= tag_hash;
    }

    hasher.write_u64(combined_origin_tags_hash);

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

impl ContextKey {
    /// Returns the underlying 64-bit hash value.
    pub const fn as_u64(&self) -> u64 {
        self.hash
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TagSetKey {
    hash: u64,
}
