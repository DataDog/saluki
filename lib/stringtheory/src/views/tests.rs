use std::{
    collections::HashMap,
    mem::{offset_of, size_of},
    num::NonZeroUsize,
    slice::SliceIndex,
    sync::Arc,
};

use super::{TaggedRange, RANGE_BITS, RANGE_MASK};
use crate::{
    interning::{FixedSizeInterner, GenericMapInterner, Interner},
    CheapMetaString, Inner, InternedUnion, MetaString, SharedUnion, Tag, UnionType, INLINED_STR_MAX_LEN,
    INLINED_STR_TAG_INDEX, UNION_TYPE_TAG_VALUE_SHARED,
};

const TEXT: &str = "prefix:abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789:suffix";

fn variants(text: &'static str) -> Vec<MetaString> {
    let capacity = NonZeroUsize::new(1024).unwrap();
    let fixed = FixedSizeInterner::<1>::new(capacity);
    let map = GenericMapInterner::new(capacity);
    vec![
        MetaString::from_static(text),
        MetaString::from(text.to_owned()),
        MetaString::from(Arc::<str>::from(text)),
        MetaString::from(fixed.try_intern(text).unwrap()),
        MetaString::from(map.try_intern(text).unwrap()),
        MetaString::from(text),
    ]
}

#[test]
fn view_layout_preserves_size_and_tag_position() {
    assert_eq!(size_of::<MetaString>(), 24);
    assert_eq!(size_of::<Inner>(), 24);
    assert_eq!(size_of::<SharedUnion>(), 24);
    assert_eq!(size_of::<InternedUnion>(), 24);
    assert_eq!(offset_of!(SharedUnion, range), 16);
    assert_eq!(offset_of!(InternedUnion, range), 16);

    let shared = MetaString::from(Arc::<str>::from(TEXT));
    let view = shared.get(7..TEXT.len() - 7).unwrap();
    // SAFETY: Every variant initializes its discriminant byte.
    assert_eq!(
        unsafe { view.inner.discriminant.data[INLINED_STR_TAG_INDEX] },
        UNION_TYPE_TAG_VALUE_SHARED
    );
}

#[test]
fn packed_range_checks_limits_and_preserves_the_tag() {
    for tag in [Tag::Shared, Tag::InternedFixedSize, Tag::InternedGenericMap] {
        let full = TaggedRange::full(tag);
        assert_eq!(full.as_str(TEXT), TEXT);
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

fn check_range<I>(text: &MetaString, index: I)
where
    I: SliceIndex<str, Output = str> + Clone,
{
    let expected = text.as_ref().get(index.clone());
    assert_eq!(text.get(index.clone()).as_deref(), expected);
    if let Some(expected) = expected {
        // SAFETY: The standard library accepted this range above.
        assert_eq!(unsafe { text.get_unchecked(index) }, expected);
    }
}

#[test]
fn get_supports_standard_string_range_forms() {
    for text in variants("aé🙂abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ") {
        check_range(&text, ..);
        check_range(&text, 1..);
        check_range(&text, ..7);
        check_range(&text, 1..7);
        check_range(&text, ..=6);
        check_range(&text, 1..=6);
        check_range(&text, (std::ops::Bound::Excluded(0), std::ops::Bound::Included(6)));
        check_range(&text, text.len()..text.len());
        check_range(&text, 2..7);
        check_range(&text, ..6);
        check_range(&text, text.len() + 1..);
        check_range(&text, ..usize::MAX);
        check_range(&text, ..=usize::MAX);
        check_range(
            &text,
            (std::ops::Bound::Excluded(usize::MAX), std::ops::Bound::Unbounded),
        );
        let start = 7;
        let end = 1;
        check_range(&text, start..end);
        let mut exhausted = 1..=1;
        assert_eq!(exhausted.next(), Some(1));
        check_range(&text, exhausted);
    }
}

#[test]
#[cfg_attr(miri, ignore)]
fn all_utf8_ranges_match_str_including_nested_views() {
    for text in variants("é🙂abcdefghijklmnopqrstuvwxyz中ABCDEFGHIJKLMNOPQRSTUVWXYZ") {
        for start in 0..=text.len() {
            for end in 0..=text.len() {
                check_range(&text, start..end);
                if let Some(view) = text.get(start..end) {
                    for (offset, _) in view.char_indices() {
                        check_range(&view, offset..);
                    }
                }
            }
        }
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
    for text in variants(TEXT) {
        let first = text.get(1..TEXT.len() - 1).unwrap();
        let second = first.get(2..first.len() - 2).unwrap();
        let third = second.get(4..second.len() - 4).unwrap();
        assert_eq!(third, &TEXT[7..TEXT.len() - 7]);
        assert_eq!(third.clone(), third);
        assert!(third.get(third.len()..third.len() + 1).is_none());
        assert_eq!(third.into_owned(), &TEXT[7..TEXT.len() - 7]);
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
    for text in variants(TEXT) {
        let view = text.get(7..TEXT.len() - 7).unwrap();
        drop(text);
        let returned = std::thread::spawn(move || {
            let clone = view.clone();
            drop(view);
            assert_eq!(clone, &TEXT[7..TEXT.len() - 7]);
            clone
        })
        .join()
        .unwrap();
        assert_eq!(returned, &TEXT[7..TEXT.len() - 7]);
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
    for text in variants("éabcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ🙂") {
        assert_eq!(text.strip_prefix("é").as_deref(), text.as_ref().strip_prefix("é"));
        assert_eq!(text.strip_prefix('é').as_deref(), text.as_ref().strip_prefix('é'));
        assert_eq!(
            text.strip_prefix(['x', 'é']).as_deref(),
            text.as_ref().strip_prefix(['x', 'é'])
        );
        let prefix = "é";
        let prefix_ref = &prefix;
        assert_eq!(text.strip_prefix(prefix_ref), text.strip_prefix(prefix));
        let owned_prefix = String::from(prefix);
        assert_eq!(text.strip_prefix(&owned_prefix), text.strip_prefix(prefix));
        let chars = ['x', 'é'];
        let chars_ref = &chars;
        assert_eq!(text.strip_prefix(chars_ref), text.strip_prefix(&chars[..]));
        assert_eq!(text.strip_prefix(|c: char| !c.is_ascii()), text.strip_prefix('é'));
        assert_eq!(text.strip_suffix("🙂").as_deref(), text.as_ref().strip_suffix("🙂"));
        assert_eq!(text.strip_suffix('🙂').as_deref(), text.as_ref().strip_suffix('🙂'));
        assert_eq!(text.strip_suffix(['x', '🙂']), text.strip_suffix('🙂'));
        assert_eq!(text.strip_suffix(|c: char| !c.is_ascii()), text.strip_suffix('🙂'));
        assert!(text.strip_prefix("missing").is_none());
        assert!(text.strip_suffix("missing").is_none());
        assert_eq!(text.strip_prefix("").unwrap(), text);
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
        for text in variants(input) {
            assert_eq!(text.trim_ascii(), input.trim_ascii());
            assert_eq!(text.trim_ascii_start(), input.trim_ascii_start());
            assert_eq!(text.trim_ascii_end(), input.trim_ascii_end());
            assert_eq!(text.trim(), input.trim());
            assert_eq!(text.trim_start(), input.trim_start());
            assert_eq!(text.trim_end(), input.trim_end());
            assert_eq!(text, input);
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
    for text in variants(TEXT) {
        let view = text.get(7..TEXT.len() - 7).unwrap();
        let expected = &TEXT[7..TEXT.len() - 7];
        assert_eq!(view, MetaString::from(expected));
        assert_eq!(view.cmp(&MetaString::from(expected)), std::cmp::Ordering::Equal);
        assert_eq!(format!("{view}"), expected);
        assert_eq!(format!("{view:?}"), format!("{expected:?}"));
        let mut map = HashMap::new();
        map.insert(view.clone(), 42);
        assert_eq!(map.get(expected), Some(&42));
        assert_eq!(view.into_owned(), expected);
    }
}

#[test]
fn views_serialize_only_the_visible_text() {
    for text in variants(TEXT) {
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
        assert_eq!(borrowed_text, expected);
        assert_eq!(owned_text, expected);
    }
}
