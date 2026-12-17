use std::{
    collections::HashMap,
    fmt::Debug,
    num::NonZeroUsize,
    ops::Bound,
    slice::SliceIndex,
    sync::{Arc, Weak},
};

use proptest::{collection::vec as arb_vec, prelude::*, sample::Index, test_runner::TestCaseError};

use super::{TaggedRange, RANGE_BITS, RANGE_MASK};
use crate::{
    interning::{FixedSizeInterner, GenericMapInterner, Interner},
    CheapMetaString, MetaString, Tag, UnionType, INLINED_STR_MAX_LEN,
};

const TEXT: &str = "prefix:abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789:suffix";

/// The constructor used to build one source string in [`Sources`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Source {
    Static,
    Owned,
    Shared,
    InternedFixedSize,
    InternedGenericMap,
    Inlined,
}

/// The same text, built once with every `MetaString` constructor.
///
/// Only the source strings hold their owners. The fixture holds the shared allocation through a weak reference, and
/// holds both interner instances, so a test can count the live owners.
struct Sources {
    strings: Vec<(Source, MetaString)>,
    shared: Weak<str>,
    fixed: FixedSizeInterner<1>,
    map: GenericMapInterner,
}

impl Sources {
    /// Returns the number of live references to the owner of `source`, or `None` if that source has no owner.
    fn owner_count(&self, source: Source) -> Option<usize> {
        match source {
            Source::Shared => Some(self.shared.strong_count()),
            Source::InternedFixedSize => Some(self.fixed.len()),
            Source::InternedGenericMap => Some(self.map.len()),
            Source::Static | Source::Owned | Source::Inlined => None,
        }
    }
}

fn sources(text: &'static str) -> Sources {
    let capacity = NonZeroUsize::new(1024).unwrap();
    let fixed = FixedSizeInterner::<1>::new(capacity);
    let map = GenericMapInterner::new(capacity);
    let shared = Arc::<str>::from(text);
    let weak = Arc::downgrade(&shared);
    let mut strings = vec![
        (Source::Static, MetaString::from_static(text)),
        (Source::Owned, MetaString::from(text.to_owned())),
        (Source::Shared, MetaString::from(shared)),
        (
            Source::InternedFixedSize,
            MetaString::from(fixed.try_intern(text).expect("interner sized for one entry")),
        ),
        (
            Source::InternedGenericMap,
            MetaString::from(map.try_intern(text).expect("interner sized for one entry")),
        ),
    ];
    if !text.is_empty() {
        if let Some(inlined) = MetaString::try_inline(text) {
            strings.push((Source::Inlined, inlined));
        }
    }
    Sources {
        strings,
        shared: weak,
        fixed,
        map,
    }
}

/// Returns `text` built with every `MetaString` constructor.
///
/// This function drops both interner instances before it returns, so the interned strings outlive their interner.
fn variants(text: &'static str) -> Vec<(Source, MetaString)> {
    sources(text).strings
}

/// Returns the storage that the `get` documentation specifies for a view of `len` bytes of a `parent` string.
fn expected_view_type(parent: &UnionType, len: usize) -> UnionType {
    match parent {
        _ if len == 0 => UnionType::Empty,
        UnionType::Static => UnionType::Static,
        _ if len <= INLINED_STR_MAX_LEN => UnionType::Inlined,
        UnionType::Owned => UnionType::Shared,
        UnionType::Shared => UnionType::Shared,
        UnionType::InternedFixedSize => UnionType::InternedFixedSize,
        UnionType::InternedGenericMap => UnionType::InternedGenericMap,
        UnionType::Empty | UnionType::Inlined => unreachable!("a {parent:?} string can't have a {len}-byte view"),
    }
}

#[test]
fn packed_range_checks_limits_and_preserves_the_tag() {
    for tag in [Tag::Shared, Tag::InternedFixedSize, Tag::InternedGenericMap] {
        let full = TaggedRange::full(tag);
        assert_eq!(full.as_str(TEXT), TEXT);
        assert_eq!(full.with_range(7, 3).unwrap().as_str(TEXT), "abc");
        for start in [0, 1, RANGE_MASK] {
            for len in [1, RANGE_MASK] {
                let range = full.with_range(start, len).unwrap();
                assert_eq!(range.start(), start);
                assert_eq!((range.0 >> RANGE_BITS) & RANGE_MASK, len);
                assert_eq!(range.tag(), full.tag());
                assert_eq!(range.0.to_le_bytes()[7], full.tag());
                assert_eq!(range.0.to_be_bytes()[0], full.tag());
            }
        }
        assert!(full.with_range(RANGE_MASK + 1, 1).is_none());
        assert!(full.with_range(0, RANGE_MASK + 1).is_none());
        assert!(full.with_range(usize::MAX, 1).is_none());
        assert!(full.with_range(0, usize::MAX).is_none());
    }
}

/// Asserts that `get` and `get_unchecked` return `expected` for `index`.
#[track_caller]
fn assert_get<I>(source: Source, text: &MetaString, index: I, expected: Option<&str>)
where
    I: SliceIndex<str, Output = str> + Clone + Debug,
{
    let view = text.get(index.clone());
    assert_eq!(view.as_deref(), expected, "{source:?} source, index {index:?}");
    if let Some(view) = view {
        if view.is_empty() {
            assert_eq!(
                view.inner.get_union_type(),
                UnionType::Empty,
                "{source:?} source, index {index:?}"
            );
        }
        // SAFETY: `get` accepted this index above.
        let unchecked = unsafe { text.get_unchecked(index.clone()) };
        assert_eq!(unchecked, view, "{source:?} source, index {index:?}");
    }
}

#[test]
fn get_returns_the_expected_text_for_common_ranges() {
    // Byte offsets: `a` is 0, `é` is 1..3, `🙂` is 3..7, and the alphabet starts at 7.
    const INPUT: &str = "aé🙂abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const ALPHABET: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let len = INPUT.len();
    for (source, text) in variants(INPUT) {
        // Full, open, and contained ranges.
        assert_get(source, &text, .., Some(INPUT));
        assert_get(source, &text, ..7, Some("aé🙂"));
        assert_get(source, &text, 7.., Some(ALPHABET));
        assert_get(source, &text, 1..7, Some("é🙂"));
        assert_get(source, &text, 1..=6, Some("é🙂"));
        assert_get(source, &text, ..=6, Some("aé🙂"));
        assert_get(source, &text, (Bound::Excluded(0), Bound::Included(6)), Some("é🙂"));

        // Empty ranges.
        assert_get(source, &text, 0..0, Some(""));
        assert_get(source, &text, 3..3, Some(""));
        assert_get(source, &text, len..len, Some(""));
        assert_get(source, &text, len.., Some(""));

        // Out of bounds.
        assert_get(source, &text, len + 1.., None);
        assert_get(source, &text, ..len + 1, None);

        // Overflowing bounds.
        assert_get(source, &text, ..usize::MAX, None);
        assert_get(source, &text, ..=usize::MAX, None);
        assert_get(source, &text, (Bound::Excluded(usize::MAX), Bound::Unbounded), None);

        // Reversed bounds.
        let (start, end) = (7, 1);
        assert_get(source, &text, start..end, None);

        // Bounds inside a character.
        assert_get(source, &text, 2.., None);
        assert_get(source, &text, ..2, None);
        assert_get(source, &text, 1..4, None);

        // An exhausted inclusive range is empty at its end. The property tests don't generate this form.
        let mut exhausted = 7..=7;
        assert_eq!(exhausted.next(), Some(7));
        assert_get(source, &text, exhausted, Some(""));
    }
}

#[test]
fn views_at_the_inline_threshold_use_the_documented_storage() {
    for (source, text) in variants(TEXT) {
        let short = text.get(..INLINED_STR_MAX_LEN).unwrap();
        let long = text.get(..INLINED_STR_MAX_LEN + 1).unwrap();
        let (expected_short, expected_long) = match source {
            Source::Static => (UnionType::Static, UnionType::Static),
            Source::Owned | Source::Shared => (UnionType::Inlined, UnionType::Shared),
            Source::InternedFixedSize => (UnionType::Inlined, UnionType::InternedFixedSize),
            Source::InternedGenericMap => (UnionType::Inlined, UnionType::InternedGenericMap),
            Source::Inlined => unreachable!("TEXT is too long to inline"),
        };
        assert_eq!(short.inner.get_union_type(), expected_short, "{source:?} source");
        assert_eq!(long.inner.get_union_type(), expected_long, "{source:?} source");
        assert_eq!(short, &TEXT[..INLINED_STR_MAX_LEN]);
        assert_eq!(long, &TEXT[..INLINED_STR_MAX_LEN + 1]);
    }
}

#[test]
fn shared_views_keep_the_original_owner_alive() {
    let owner: Arc<str> = Arc::from(TEXT);
    let weak = Arc::downgrade(&owner);
    let pointer = owner.as_ptr();
    let text = MetaString::from(owner.clone());
    let view = text.strip_prefix("prefix:").unwrap();
    let nested = view.strip_suffix(":suffix").unwrap();
    assert_eq!(view.as_ptr(), pointer.wrapping_add(7));
    assert_eq!(nested.as_ptr(), pointer.wrapping_add(7));
    assert_eq!(Arc::strong_count(&owner), 4);

    let clone = nested.try_cheap_clone().unwrap();
    assert_eq!(Arc::strong_count(&owner), 5);
    drop((owner, text, view, nested));
    assert_eq!(clone, &TEXT[7..TEXT.len() - 7]);
    assert_eq!(weak.strong_count(), 1);
    assert_eq!(clone.into_owned(), &TEXT[7..TEXT.len() - 7]);
    assert!(weak.upgrade().is_none());
}

#[test]
fn nested_views_compose_offsets_and_lengths() {
    for (source, text) in variants(TEXT) {
        let first = text.get(1..TEXT.len() - 1).unwrap();
        let second = first.get(2..first.len() - 2).unwrap();
        let third = second.get(4..second.len() - 4).unwrap();
        assert_eq!(third, &TEXT[7..TEXT.len() - 7], "{source:?} source");
        assert_eq!(third.clone(), third, "{source:?} source");
        assert!(third.get(third.len()..third.len() + 1).is_none(), "{source:?} source");
        assert_eq!(third.into_owned(), &TEXT[7..TEXT.len() - 7], "{source:?} source");
    }
}

fn check_interner_reclamation(interner: impl Interner) {
    let text = MetaString::from(interner.try_intern(TEXT).unwrap());
    let view = text.get(7..TEXT.len() - 7).unwrap();
    assert_eq!(view.as_ptr(), text.as_ptr().wrapping_add(7));
    assert_eq!(interner.len(), 1);
    let clone = view.clone();
    drop((text, view));

    let replacement = TEXT.to_ascii_lowercase();
    assert!(
        interner.try_intern(&replacement).is_none(),
        "the live view must prevent entry reclamation"
    );
    assert_eq!(clone, &TEXT[7..TEXT.len() - 7]);
    drop(clone);
    assert!(
        interner.try_intern(&replacement).is_some(),
        "the last view must release the entry"
    );
}

#[test]
fn interned_views_prevent_reclamation_until_the_last_drop() {
    let capacity = NonZeroUsize::new(128).unwrap();
    check_interner_reclamation(FixedSizeInterner::<1>::new(capacity));
    check_interner_reclamation(GenericMapInterner::new(capacity));
}

#[test]
fn views_can_outlive_the_interner_and_cross_threads() {
    // `variants` drops both interner instances before it returns their handles.
    for (source, text) in variants(TEXT) {
        let view = text.get(7..TEXT.len() - 7).unwrap();
        drop(text);
        let returned = std::thread::spawn(move || {
            let clone = view.clone();
            drop(view);
            assert_eq!(clone, &TEXT[7..TEXT.len() - 7], "{source:?} source");
            clone
        })
        .join()
        .unwrap();
        assert_eq!(returned, &TEXT[7..TEXT.len() - 7], "{source:?} source");
    }
}

#[test]
fn short_and_empty_views_do_not_retain_shared_storage() {
    let owner: Arc<str> = Arc::from(TEXT);
    let weak = Arc::downgrade(&owner);
    let text = MetaString::from(owner);
    let short = text.get(7..7 + INLINED_STR_MAX_LEN).unwrap();
    let empty = text.get(text.len()..).unwrap();
    assert_eq!(short.inner.get_union_type(), UnionType::Inlined);
    assert_eq!(empty.inner.get_union_type(), UnionType::Empty);
    drop(text);
    assert!(weak.upgrade().is_none());
    assert_eq!(short, &TEXT[7..7 + INLINED_STR_MAX_LEN]);
}

#[test]
fn static_views_remain_static_even_when_short() {
    let text = MetaString::from_static(TEXT);
    let view = text.get(7..10).unwrap();
    assert_eq!(view.inner.get_union_type(), UnionType::Static);
    assert_eq!(view.as_ptr(), TEXT.as_ptr().wrapping_add(7));
    assert_eq!(view, "abc");
}

#[test]
fn owned_views_copy_only_the_selection_and_preserve_the_source() {
    let mut owned = String::with_capacity(256);
    owned.push_str(TEXT);
    let pointer = owned.as_ptr();
    let text = MetaString::from(owned);
    let borrowed = text.as_ref();
    let view = text.get(7..TEXT.len() - 7).unwrap();
    assert_eq!(borrowed, TEXT);
    assert_eq!(text.inner.get_union_type(), UnionType::Owned);
    assert_eq!(view.inner.get_union_type(), UnionType::Shared);
    assert_ne!(view.as_ptr(), pointer.wrapping_add(7));
    let original = text.into_owned();
    assert_eq!(original.as_ptr(), pointer);
    assert_eq!(original.capacity(), 256);
    assert_eq!(view, &TEXT[7..TEXT.len() - 7]);
}

#[test]
fn owned_storage_can_be_promoted_once_for_repeated_views() {
    let mut text = MetaString::from(TEXT.to_owned());
    text.make_shared();
    assert!(text.is_cheaply_cloneable());
    let pointer = text.as_ptr();
    text.make_shared();
    assert_eq!(text.as_ptr(), pointer);
    let first = text.get(7..).unwrap();
    let second = text.get(..TEXT.len() - 7).unwrap();
    assert_eq!(first.as_ptr(), pointer.wrapping_add(7));
    assert_eq!(second.as_ptr(), pointer);
    let clone = text.clone().into_shared();
    assert_eq!(clone.as_ptr(), pointer);

    let short = MetaString::from(String::from("short")).into_shared();
    assert_eq!(short.inner.get_union_type(), UnionType::Inlined);
    let empty = MetaString::from(String::with_capacity(32)).into_shared();
    assert_eq!(empty.inner.get_union_type(), UnionType::Empty);
}

#[test]
fn stripping_supports_standard_patterns() {
    for (source, text) in variants("éabcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ🙂") {
        assert_eq!(
            text.strip_prefix("é").as_deref(),
            text.as_ref().strip_prefix("é"),
            "{source:?} source"
        );
        assert_eq!(
            text.strip_prefix('é').as_deref(),
            text.as_ref().strip_prefix('é'),
            "{source:?} source"
        );
        assert_eq!(
            text.strip_prefix(['x', 'é']).as_deref(),
            text.as_ref().strip_prefix(['x', 'é'])
        );
        let prefix = "é";
        let prefix_ref = &prefix;
        assert_eq!(
            text.strip_prefix(prefix_ref),
            text.strip_prefix(prefix),
            "{source:?} source"
        );
        let owned_prefix = String::from(prefix);
        assert_eq!(
            text.strip_prefix(&owned_prefix),
            text.strip_prefix(prefix),
            "{source:?} source"
        );
        let chars = ['x', 'é'];
        let chars_ref = &chars;
        assert_eq!(
            text.strip_prefix(chars_ref),
            text.strip_prefix(&chars[..]),
            "{source:?} source"
        );
        assert_eq!(
            text.strip_prefix(|c: char| !c.is_ascii()),
            text.strip_prefix('é'),
            "{source:?} source"
        );
        assert_eq!(
            text.strip_suffix("🙂").as_deref(),
            text.as_ref().strip_suffix("🙂"),
            "{source:?} source"
        );
        assert_eq!(
            text.strip_suffix('🙂').as_deref(),
            text.as_ref().strip_suffix('🙂'),
            "{source:?} source"
        );
        assert_eq!(
            text.strip_suffix(['x', '🙂']),
            text.strip_suffix('🙂'),
            "{source:?} source"
        );
        assert_eq!(
            text.strip_suffix(|c: char| !c.is_ascii()),
            text.strip_suffix('🙂'),
            "{source:?} source"
        );
        assert!(text.strip_prefix("missing").is_none(), "{source:?} source");
        assert!(text.strip_suffix("missing").is_none(), "{source:?} source");
        assert_eq!(text.strip_prefix("").unwrap(), text, "{source:?} source");
        assert_eq!(text.strip_suffix("").unwrap(), text);
        assert!(text.strip_prefix(text.as_ref()).unwrap().is_empty());
        assert!(text.strip_suffix(text.as_ref()).unwrap().is_empty());
    }
    assert_eq!(MetaString::from("aaaa").strip_prefix("aa").unwrap(), "aa");
    assert_eq!(MetaString::from("aaaa").strip_suffix("aa").unwrap(), "aa");
}

#[test]
fn trimming_matches_ascii_and_unicode_str_semantics() {
    let cases = [
        "",
        " ",
        "\t\n\r\u{000b}\u{000c}",
        "\u{85}\u{a0}\u{2003}",
        "abc",
        "é🙂",
        " \té🙂\n ",
        "\u{a0}é🙂\u{2003}",
        " \u{a0}é🙂\u{2003} ",
        "\u{200b}abc\u{200b}",
        " \tabcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n ",
        " \u{a0}abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\u{2003} ",
    ];
    for input in cases {
        for (source, text) in variants(input) {
            assert_eq!(text.trim_ascii(), input.trim_ascii(), "{source:?} source");
            assert_eq!(text.trim_ascii_start(), input.trim_ascii_start(), "{source:?} source");
            assert_eq!(text.trim_ascii_end(), input.trim_ascii_end(), "{source:?} source");
            assert_eq!(text.trim(), input.trim(), "{source:?} source");
            assert_eq!(text.trim_start(), input.trim_start(), "{source:?} source");
            assert_eq!(text.trim_end(), input.trim_end(), "{source:?} source");
            assert_eq!(text, input, "{source:?} source");
        }
    }
}

#[test]
fn trimming_a_shared_string_keeps_the_same_allocation() {
    let input = " \u{a0}abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ\u{2003} ";
    let owner: Arc<str> = Arc::from(input);
    let text = MetaString::from(owner.clone());
    for trim in [
        MetaString::trim,
        MetaString::trim_start,
        MetaString::trim_end,
        MetaString::trim_ascii,
        MetaString::trim_ascii_start,
        MetaString::trim_ascii_end,
    ] {
        let view = trim(&text);
        assert_eq!(view.inner.get_union_type(), UnionType::Shared);
        assert_eq!(Arc::strong_count(&owner), 3);
    }
    assert_eq!(Arc::strong_count(&owner), 2);
}

#[test]
fn views_have_the_value_semantics_of_the_visible_text() {
    for (source, text) in variants(TEXT) {
        let view = text.get(7..TEXT.len() - 7).unwrap();
        let expected = &TEXT[7..TEXT.len() - 7];
        assert_eq!(view, MetaString::from(expected), "{source:?} source");
        assert_eq!(
            view.cmp(&MetaString::from(expected)),
            std::cmp::Ordering::Equal,
            "{source:?} source"
        );
        assert_eq!(format!("{view}"), expected, "{source:?} source");
        assert_eq!(format!("{view:?}"), format!("{expected:?}"), "{source:?} source");
        let mut map = HashMap::new();
        map.insert(view.clone(), 42);
        assert_eq!(map.get(expected), Some(&42), "{source:?} source");
        assert_eq!(view.into_owned(), expected, "{source:?} source");
    }
}

#[test]
fn views_serialize_only_the_visible_text() {
    for (source, text) in variants(TEXT) {
        let view = text.get(7..TEXT.len() - 7).unwrap();
        let expected = &TEXT[7..TEXT.len() - 7];
        assert_eq!(
            serde_json::to_string(&view).unwrap(),
            serde_json::to_string(expected).unwrap()
        );
        let borrowed_chars = protobuf::Chars::from(&view);
        let owned_chars = protobuf::Chars::from(view);
        let borrowed_text: &str = borrowed_chars.as_ref();
        let owned_text: &str = owned_chars.as_ref();
        assert_eq!(borrowed_text, expected, "{source:?} source");
        assert_eq!(owned_text, expected, "{source:?} source");
    }
}
// Property tests cover the shared mechanisms. Every view method selects part of its text with the matching `str` method
// and passes it to `Inner::view`, so the unit tests above cover that per-method step.

/// A slice between two character boundaries, chosen relative to the string it slices, so the same value works at
/// any nesting depth.
#[derive(Clone, Debug)]
enum Subslice {
    Full,
    Between(Index, Index),
}

impl Subslice {
    fn of<'a>(&self, s: &'a str) -> &'a str {
        match self {
            Self::Full => s,
            Self::Between(a, b) => {
                let boundaries = s
                    .char_indices()
                    .map(|(offset, _)| offset)
                    .chain([s.len()])
                    .collect::<Vec<_>>();
                let (a, b) = (*a.get(&boundaries), *b.get(&boundaries));
                &s[a.min(b)..a.max(b)]
            }
        }
    }
}

/// Builds a view of `value`, a slice of the text of `parent`, whose text is `model`, and checks the view and a clone of it.
///
/// The view must hold the same text as `value` and use the storage that the `get` documentation specifies. A view
/// that reuses the parent's storage must point at the bytes of `value` in that storage. A view of an owned string must
/// be a copy.
fn check_view(source: Source, parent: &MetaString, model: &str, value: &str) -> Result<MetaString, TestCaseError> {
    // SAFETY: `value` is a slice of `model`, which is the text of `parent`.
    let view = MetaString {
        inner: unsafe {
            parent
                .inner
                .view(parent.as_ref().get_unchecked(subslice_range(model, value)))
        },
    };
    prop_assert_eq!(&view, value, "{:?} source", source);

    let parent_type = parent.inner.get_union_type();
    let view_type = view.inner.get_union_type();
    prop_assert_eq!(
        &view_type,
        &expected_view_type(&parent_type, value.len()),
        "{:?} source, {:?} parent",
        source,
        parent_type
    );

    let parent_bytes = parent.as_ptr().addr()..parent.as_ptr().addr() + parent.len();
    match view_type {
        // These views store their own bytes.
        UnionType::Empty | UnionType::Inlined => {}
        _ if parent_type == UnionType::Owned => {
            prop_assert!(!parent_bytes.contains(&view.as_ptr().addr()), "{:?} source", source);
        }
        _ => {
            let offset = value.as_ptr().addr() - model.as_ptr().addr();
            prop_assert_eq!(
                view.as_ptr(),
                parent.as_ptr().wrapping_add(offset),
                "{:?} source",
                source
            );
        }
    }

    // A clone keeps the range and the storage. `into_owned` copies only the visible text.
    let clone = view.clone();
    prop_assert_eq!(&clone, value, "{:?} source", source);
    prop_assert_eq!(&clone.inner.get_union_type(), &view_type, "{:?} source", source);
    if view_type != UnionType::Inlined {
        prop_assert_eq!(clone.as_ptr(), view.as_ptr(), "{:?} source", source);
    }
    prop_assert_eq!(clone.into_owned(), value, "{:?} source", source);

    Ok(view)
}

/// Returns the byte range of `value` within `model`.
fn subslice_range(model: &str, value: &str) -> std::ops::Range<usize> {
    let start = value.as_ptr().addr() - model.as_ptr().addr();
    start..start + value.len()
}

/// Returns `text` as a `'static` string, which the static source needs.
///
/// Miri doesn't run the property tests, so the leak is harmless.
fn leak(text: String) -> &'static str {
    Box::leak(text.into_boxed_str())
}

/// Generates text with 1-, 2-, 3-, and 4-byte characters, and lengths on both sides of the inline limit.
fn arb_text() -> impl Strategy<Value = String> {
    let chars = prop_oneof![
        4 => prop::char::range('a', 'z'),
        1 => Just(' '),
        1 => Just('é'),
        1 => Just('中'),
        1 => Just('🙂'),
    ];
    arb_vec(chars, 0..=64).prop_map(String::from_iter)
}

fn arb_subslice() -> impl Strategy<Value = Subslice> {
    prop_oneof![
        1 => Just(Subslice::Full),
        8 => (any::<Index>(), any::<Index>()).prop_map(|(a, b)| Subslice::Between(a, b)),
    ]
}

/// Generates a range field value, mostly within the packed limit, and sometimes past it.
fn arb_range_field() -> impl Strategy<Value = usize> {
    prop_oneof![
        8 => 1..=RANGE_MASK,
        1 => Just(RANGE_MASK),
        1 => RANGE_MASK + 1..=usize::MAX,
    ]
}

proptest! {
    #[test]
    #[cfg_attr(miri, ignore)]
    fn property_test_views_of_views_hold_their_text_and_owner(
        text in arb_text(),
        subslices in arb_vec(arb_subslice(), 1..=4),
    ) {
        let text = leak(text);
        let mut sources = sources(text);
        for (source, root) in std::mem::take(&mut sources.strings) {
            let root_type = root.inner.get_union_type();
            let mut model = text;
            let mut chain = vec![root];
            for subslice in &subslices {
                let value = subslice.of(model);
                let view = check_view(source, chain.last().unwrap(), model, value)?;
                model = value;
                chain.push(view);
            }

            // Keep only the last view. It must still hold its text, and hold the original owner only if it
            // reuses that owner's storage.
            let last = chain.pop().unwrap();
            drop(chain);
            prop_assert_eq!(&last, model, "{:?} source", source);
            if let Some(count) = sources.owner_count(source) {
                let retains_owner = root_type != UnionType::Empty && last.inner.get_union_type() == root_type;
                prop_assert_eq!(count, usize::from(retains_owner), "{:?} source", source);
                drop(last);
                prop_assert_eq!(sources.owner_count(source), Some(0), "{:?} source", source);
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn property_test_make_shared_converts_only_owned_storage(
        text in arb_text(),
        subslice in arb_subslice(),
    ) {
        let text = leak(text);
        let mut sources = sources(text);
        for (source, root) in std::mem::take(&mut sources.strings) {
            // A view adds a partial range for the shared and interned sources.
            let value = subslice.of(text);
            let view = check_view(source, &root, text, value)?;
            for (mut string, expected_text) in [(root, text), (view, value)] {
                let before_type = string.inner.get_union_type();
                let before_ptr = string.as_ptr();
                let before_owners = sources.owner_count(source);
                string.make_shared();

                prop_assert_eq!(&string, expected_text, "{:?} source", source);
                let was_owned = before_type == UnionType::Owned;
                let expected_type = match before_type {
                    UnionType::Owned if expected_text.len() <= INLINED_STR_MAX_LEN => UnionType::Inlined,
                    UnionType::Owned => UnionType::Shared,
                    other => other,
                };
                prop_assert_eq!(&string.inner.get_union_type(), &expected_type, "{:?} source", source);
                if !was_owned {
                    prop_assert_eq!(string.as_ptr(), before_ptr, "{:?} source", source);
                }
                prop_assert_eq!(sources.owner_count(source), before_owners, "{:?} source", source);
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn property_test_packed_range_holds_any_offset_and_length_within_the_limit(
        tag in prop_oneof![Just(Tag::Shared), Just(Tag::InternedFixedSize), Just(Tag::InternedGenericMap)],
        start in prop_oneof![1 => Just(0), 8 => arb_range_field()],
        len in arb_range_field(),
    ) {
        let full = TaggedRange::full(tag);
        let range = full.with_range(start, len);
        prop_assert_eq!(range.is_some(), start <= RANGE_MASK && len <= RANGE_MASK);
        if let Some(range) = range {
            prop_assert_eq!(range.start(), start);
            prop_assert_eq!((range.0 >> RANGE_BITS) & RANGE_MASK, len);
            prop_assert_eq!(range.tag(), full.tag());
            prop_assert_eq!(range.0.to_le_bytes()[7], full.tag());
        }
    }
}
