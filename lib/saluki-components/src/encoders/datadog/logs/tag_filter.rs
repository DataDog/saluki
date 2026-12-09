//! Log tag filters.
//!
//! A port of the Agent's `comp/logs-library/tagfilter` package
//! (<https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/comp/logs-library/tagfilter/tagfilter.go>).
//! Filters remove tags from the envelope `ddtags` of a log before it is sent.
//!
//! Each pattern has the form `key:value`. The key matches the part of a tag before its first colon exactly, and can't
//! contain `*`. The value matches the rest of the tag, and `*` in it matches zero or more characters. Matching ignores
//! the case of ASCII letters only. A tag without a colon matches no pattern.
//!
//! An exclude pattern removes the tags that it matches, unless an include pattern matches them too. Include patterns
//! never remove a tag.

use saluki_common::collections::{FastHashMap, FastHashSet};

/// The longest tag key that [`lookup_key`] converts to lowercase without allocating.
const KEY_BUFFER_LEN: usize = 128;

/// A pattern that [`LogsTagFilters::compile`] rejects, with the reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RejectedTagFilterPattern {
    /// The pattern, trimmed.
    pub pattern: String,

    /// The reason that the pattern is rejected, worded as the Agent's.
    ///
    /// The pattern is quoted with Rust's string escaping, which differs from the Agent's Go quoting for control
    /// characters: a NUL is `\0` here and `\x00` in the Agent.
    pub reason: String,
}

/// What [`LogsTagFilters::compile`] does with the patterns it gets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagFiltersReport {
    /// The patterns that are rejected, in their configured order. Include patterns come first.
    pub rejected: Vec<RejectedTagFilterPattern>,

    /// Warnings about patterns that are kept.
    pub warnings: Vec<String>,
}

/// Compiled include and exclude tag filters.
///
/// The default value removes no tags.
#[derive(Clone, Debug, Default)]
pub struct LogsTagFilters {
    by_key: FastHashMap<String, KeyRules>,
    /// Whether any exclude pattern is kept.
    has_exclude: bool,
    /// The length of the longest key that has rules.
    max_key_len: usize,
}

/// The rules for one tag key.
#[derive(Clone, Debug, Default)]
struct KeyRules {
    include_any: bool,
    include_values: Vec<ValueGlob>,
    exclude_any: bool,
    exclude_values: Vec<ValueGlob>,
}

/// A tag value pattern, split on `*`, with its ASCII letters in lowercase.
#[derive(Clone, Debug)]
struct ValueGlob {
    segments: Vec<String>,
}

impl LogsTagFilters {
    /// Compiles the include and exclude patterns.
    ///
    /// Each pattern is trimmed first. A pattern that is not valid is left out and reported in the returned report. Each
    /// distinct pattern adds at most one rejection or warning for each list: valid patterns are compared without ASCII
    /// case, and other patterns exactly.
    pub fn compile<I, E>(include: I, exclude: E) -> (Self, TagFiltersReport)
    where
        I: IntoIterator,
        I::Item: AsRef<str>,
        E: IntoIterator,
        E::Item: AsRef<str>,
    {
        let mut report = TagFiltersReport::default();
        let mut by_key = FastHashMap::default();
        compile_list(&mut by_key, include, false, &mut report);
        let has_exclude = compile_list(&mut by_key, exclude, true, &mut report);
        let max_key_len = by_key.keys().map(String::len).max().unwrap_or_default();
        (
            Self {
                by_key,
                has_exclude,
                max_key_len,
            },
            report,
        )
    }

    /// Returns `true` if the filters remove no tags, because they have no exclude patterns.
    pub fn is_empty(&self) -> bool {
        !self.has_exclude
    }

    /// Returns `true` if the filters keep the tag.
    pub fn retains(&self, tag: &str) -> bool {
        match tag.split_once(':') {
            Some((key, value)) => !self.removes(key, value),
            None => true,
        }
    }

    /// Returns `true` if an exclude pattern matches the tag and no include pattern does.
    fn removes(&self, key: &str, value: &str) -> bool {
        // No key with rules is this long, so don't lowercase it.
        if key.len() > self.max_key_len {
            return false;
        }
        let Some(rules) = lookup_key(&self.by_key, key) else {
            return false;
        };
        if rules.include_any || rules.include_values.iter().any(|glob| glob.matches(value)) {
            return false;
        }
        rules.exclude_any || rules.exclude_values.iter().any(|glob| glob.matches(value))
    }
}

/// Compiles one list of patterns into `by_key`, and returns `true` if it keeps any pattern.
///
/// A duplicate pattern is left out before it's checked, so that it adds no second rejection or warning.
fn compile_list<P>(
    by_key: &mut FastHashMap<String, KeyRules>, patterns: P, is_exclude: bool, report: &mut TagFiltersReport,
) -> bool
where
    P: IntoIterator,
    P::Item: AsRef<str>,
{
    let mut seen = FastHashSet::default();
    let mut kept = false;
    for raw in patterns {
        let pattern = raw.as_ref().trim();
        let parsed = parse_pattern(pattern);
        let dedup_key = match parsed {
            Ok(_) => pattern.to_ascii_lowercase(),
            Err(_) => pattern.to_string(),
        };
        if !seen.insert(dedup_key) {
            continue;
        }

        let (key, value) = match parsed {
            Ok(parsed) => parsed,
            Err(invalid) => {
                report.rejected.push(RejectedTagFilterPattern {
                    pattern: pattern.to_string(),
                    reason: invalid.reason(pattern),
                });
                continue;
            }
        };

        let key = key.to_ascii_lowercase();
        if is_exclude && matches!(key.as_str(), "source" | "service" | "host") {
            report.warnings.push(format!(
                "exclude pattern {pattern:?} targets {key:?}, which remains present as a log attribute"
            ));
        }

        let rules = by_key.entry(key).or_default();
        if value == "*" {
            if is_exclude {
                rules.exclude_any = true;
            } else {
                rules.include_any = true;
            }
        } else {
            let glob = ValueGlob {
                segments: value.to_ascii_lowercase().split('*').map(str::to_string).collect(),
            };
            if is_exclude {
                rules.exclude_values.push(glob);
            } else {
                rules.include_values.push(glob);
            }
        }
        kept = true;
    }
    kept
}

/// Why a pattern is rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InvalidPattern {
    Empty,
    MatchesEveryTag,
    NoColon,
    EmptyKey,
    WildcardInKey,
}

impl InvalidPattern {
    /// Returns the reason that `pattern` is rejected, worded as the Agent's, with Rust's string escaping.
    fn reason(self, pattern: &str) -> String {
        match self {
            Self::Empty => format!("pattern {pattern:?} is empty"),
            Self::MatchesEveryTag => format!("pattern {pattern:?} would match every tag and is not allowed"),
            Self::NoColon => format!("pattern {pattern:?} must use key:value syntax"),
            Self::EmptyKey => format!("pattern {pattern:?} has an empty key"),
            Self::WildcardInKey => {
                format!("pattern {pattern:?} has \"*\" in the key; wildcards are only allowed in the value")
            }
        }
    }
}

/// Splits a trimmed pattern into its key and value.
fn parse_pattern(pattern: &str) -> Result<(&str, &str), InvalidPattern> {
    if pattern.is_empty() {
        return Err(InvalidPattern::Empty);
    }
    if pattern == "*" || pattern == "*:*" {
        return Err(InvalidPattern::MatchesEveryTag);
    }
    let Some((key, value)) = pattern.split_once(':') else {
        return Err(InvalidPattern::NoColon);
    };
    if key.is_empty() {
        return Err(InvalidPattern::EmptyKey);
    }
    if key.contains('*') {
        return Err(InvalidPattern::WildcardInKey);
    }
    Ok((key, value))
}

/// Returns the rules for `key`, ignoring the case of its ASCII letters.
///
/// A key with ASCII uppercase letters is lowercased into a stack buffer when it fits, so that encoding doesn't allocate
/// for ordinary keys.
fn lookup_key<'a>(by_key: &'a FastHashMap<String, KeyRules>, key: &str) -> Option<&'a KeyRules> {
    if !key.bytes().any(|b| b.is_ascii_uppercase()) {
        return by_key.get(key);
    }
    let mut buffer = [0; KEY_BUFFER_LEN];
    match buffer.get_mut(..key.len()) {
        Some(lowercase) => {
            lowercase.copy_from_slice(key.as_bytes());
            lowercase.make_ascii_lowercase();
            // Lowercasing ASCII letters keeps the bytes valid UTF-8.
            by_key.get(simdutf8::basic::from_utf8(lowercase).ok()?)
        }
        None => by_key.get(&key.to_ascii_lowercase()),
    }
}

impl ValueGlob {
    /// Returns `true` if the value matches, ignoring the case of ASCII letters.
    ///
    /// The matching works on bytes, as the Agent's does.
    fn matches(&self, value: &str) -> bool {
        let mut value = value.as_bytes();
        let (head, rest) = match self.segments.split_first() {
            Some(split) => split,
            None => return value.is_empty(),
        };
        let head = head.as_bytes();
        let Some((tail, middle)) = rest.split_last() else {
            return value.eq_ignore_ascii_case(head);
        };
        let tail = tail.as_bytes();

        if value.len() < head.len() || !value[..head.len()].eq_ignore_ascii_case(head) {
            return false;
        }
        // Consume the head before the tail matches, so that one character can't match both, as with the pattern `a*a`
        // and the value `a`.
        value = &value[head.len()..];
        if value.len() < tail.len() || !value[value.len() - tail.len()..].eq_ignore_ascii_case(tail) {
            return false;
        }
        value = &value[..value.len() - tail.len()];
        for segment in middle {
            let segment = segment.as_bytes();
            match find_ignore_ascii_case(value, segment) {
                Some(index) => value = &value[index + segment.len()..],
                None => return false,
            }
        }
        true
    }
}

/// Returns the index of the first occurrence of `needle` in `haystack`, ignoring the case of ASCII letters.
fn find_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const NO_PATTERNS: [&str; 0] = [];

    #[test]
    fn compile_rejects_invalid_patterns() {
        for (pattern, reason) in [
            ("container_id", r#"pattern "container_id" must use key:value syntax"#),
            ("*", r#"pattern "*" would match every tag and is not allowed"#),
            ("*:*", r#"pattern "*:*" would match every tag and is not allowed"#),
            ("", r#"pattern "" is empty"#),
            ("   ", r#"pattern "" is empty"#),
            (":foo", r#"pattern ":foo" has an empty key"#),
            (
                "cont*iner:foo",
                r#"pattern "cont*iner:foo" has "*" in the key; wildcards are only allowed in the value"#,
            ),
        ] {
            let (filters, report) = LogsTagFilters::compile(NO_PATTERNS, [pattern]);
            assert_eq!(report.rejected.len(), 1, "{pattern:?}");
            assert_eq!(report.rejected[0].reason, reason, "{pattern:?}");
            assert!(filters.is_empty(), "{pattern:?}");
        }
    }

    #[test]
    fn compile_reports_every_rejection_and_keeps_valid_patterns() {
        let (filters, report) =
            LogsTagFilters::compile(NO_PATTERNS, ["container_id", "*", "good:*", ":empty-key", "*:*"]);
        let rejected = report
            .rejected
            .iter()
            .map(|rejected| rejected.pattern.as_str())
            .collect::<Vec<_>>();
        assert_eq!(rejected, ["container_id", "*", ":empty-key", "*:*"]);
        assert!(!filters.is_empty());
        assert!(!filters.retains("good:x"));
    }

    #[test]
    fn compile_reports_include_rejections_before_exclude_rejections() {
        let (_, report) = LogsTagFilters::compile(["include"], ["exclude"]);
        let rejected = report
            .rejected
            .iter()
            .map(|rejected| rejected.pattern.as_str())
            .collect::<Vec<_>>();
        assert_eq!(rejected, ["include", "exclude"]);
    }

    #[test]
    fn compile_deduplicates_patterns() {
        let (_, report) = LogsTagFilters::compile(NO_PATTERNS, ["Source:*", " source:* ", "SOURCE:*", "Source:*"]);
        assert!(report.rejected.is_empty());
        assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    }

    #[test]
    fn compile_deduplicates_rejected_patterns_exactly() {
        let (_, report) = LogsTagFilters::compile(NO_PATTERNS, ["Bad", " Bad", "bad"]);
        let rejected = report
            .rejected
            .iter()
            .map(|rejected| rejected.pattern.as_str())
            .collect::<Vec<_>>();
        assert_eq!(rejected, ["Bad", "bad"]);
    }

    #[test]
    fn payload_attribute_warnings_do_not_protect_tags() {
        let (filters, report) = LogsTagFilters::compile(
            NO_PATTERNS,
            ["Source:*", "service:*", "HOST:*", "hostname:*", "env:*", "version:*"],
        );
        assert_eq!(
            report.warnings,
            [
                r#"exclude pattern "Source:*" targets "source", which remains present as a log attribute"#,
                r#"exclude pattern "service:*" targets "service", which remains present as a log attribute"#,
                r#"exclude pattern "HOST:*" targets "host", which remains present as a log attribute"#,
            ]
        );
        for tag in [
            "source:app",
            "service:web",
            "host:node",
            "hostname:node",
            "env:prod",
            "version:1",
        ] {
            assert!(!filters.retains(tag), "{tag}");
        }
    }

    #[test]
    fn include_patterns_never_warn() {
        let (_, report) = LogsTagFilters::compile(["source:*"], NO_PATTERNS);
        assert!(report.warnings.is_empty());
    }

    #[test]
    fn matching_ignores_ascii_case() {
        for (exclude, tag) in [
            ("Team:*", "team:infra"),
            ("team:*", "Team:infra"),
            ("team:INFRA", "team:infra"),
            ("team:infra", "team:INFRA"),
            ("image_tag:V1.*", "image_tag:v1.4.2"),
        ] {
            let (filters, report) = LogsTagFilters::compile(NO_PATTERNS, [exclude]);
            assert!(report.rejected.is_empty());
            assert!(!filters.retains(tag), "{exclude} should remove {tag}");
        }

        let (filters, report) = LogsTagFilters::compile(NO_PATTERNS, ["city:MÜNCHEN"]);
        assert!(report.rejected.is_empty());
        assert!(!filters.retains("city:MÜNCHEN"));
        assert!(filters.retains("city:münchen"), "non-ASCII letters must match exactly");
    }

    #[test]
    fn keys_longer_than_every_key_with_rules_are_kept() {
        let (filters, _) = LogsTagFilters::compile(NO_PATTERNS, ["k:*"]);
        assert!(filters.retains(&format!("{}:v", "K".repeat(KEY_BUFFER_LEN + 1))));
        assert!(!filters.retains("K:v"));
    }

    #[test]
    fn matching_ignores_ascii_case_of_keys_longer_than_the_key_buffer() {
        let key = "k".repeat(KEY_BUFFER_LEN + 1);
        let (filters, _) = LogsTagFilters::compile(NO_PATTERNS, [format!("{key}:*")]);
        assert!(!filters.retains(&format!("{}:v", key.to_ascii_uppercase())));
        assert!(!filters.retains(&format!("{key}:v")));
    }

    #[test]
    fn include_only_removes_nothing() {
        let (filters, _) = LogsTagFilters::compile(["foo:keep*"], NO_PATTERNS);
        assert!(filters.retains("foo:keep1"));
        assert!(filters.retains("foo:anything-else"));
        assert!(filters.is_empty());
    }

    #[test]
    fn include_wins_over_exclude() {
        for (include, retains_bar) in [("foo:keep*", false), ("foo:*", true)] {
            let (filters, _) = LogsTagFilters::compile([include], ["foo:*"]);
            assert!(filters.retains("foo:keep1"));
            assert_eq!(filters.retains("foo:bar"), retains_bar, "include {include:?}");
            assert!(filters.retains("other:bar"));
        }
    }

    #[test]
    fn value_glob_matching() {
        for (pattern, value, matches) in [
            ("bar", "bar", true),
            ("bar", "baz", false),
            ("*bar", "foobar", true),
            ("foo*", "foobar", true),
            ("foo*bar", "fooXXXbar", true),
            ("foo*bar", "foobarextra", false),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "ac", false),
            ("a*a", "a", false),
            ("foo*bar", "", false),
            ("*", "anything", true),
            ("", "", true),
            ("", "x", false),
            ("**", "", true),
            ("b:c", "b:c", true),
            ("é*", "éa", true),
            ("*é", "aé", true),
            // Matching compares bytes and doesn't normalize: a decomposed `é` doesn't match a precomposed one.
            ("a*é", "ae\u{301}", false),
        ] {
            let (filters, report) = LogsTagFilters::compile(NO_PATTERNS, [format!("val:{pattern}")]);
            assert!(report.rejected.is_empty());
            assert_eq!(
                !filters.retains(&format!("val:{value}")),
                matches,
                "pattern {pattern:?} against value {value:?}"
            );
        }
    }

    #[test]
    fn valueless_tags_always_survive() {
        let (filters, _) = LogsTagFilters::compile(NO_PATTERNS, ["standalone_tag:*"]);
        assert!(filters.retains("standalone_tag"));
        assert!(!filters.retains("standalone_tag:foo"));
        assert!(!filters.retains("standalone_tag:"));
    }

    #[test]
    fn default_removes_nothing() {
        let filters = LogsTagFilters::default();
        assert!(filters.is_empty());
        assert!(filters.retains("env:prod"));
    }

    fn tag() -> impl Strategy<Value = String> {
        "[a-cA-C]{1,2}(:[a-cA-C*é]{0,4})?"
    }

    fn pattern() -> impl Strategy<Value = String> {
        "[a-cA-C*]{0,2}:?[a-cA-C*é]{0,4}"
    }

    proptest! {
        #[test]
        fn property_test_include_patterns_never_remove_a_tag(
            include in prop::collection::vec(pattern(), 0..4),
            extra in prop::collection::vec(pattern(), 0..4),
            exclude in prop::collection::vec(pattern(), 0..4),
            tag in tag(),
        ) {
            let (filters, _) = LogsTagFilters::compile(&include, &exclude);
            let (more_includes, _) = LogsTagFilters::compile(include.iter().chain(&extra), &exclude);
            prop_assert!(!filters.retains(&tag) || more_includes.retains(&tag));
        }

        #[test]
        fn property_test_matching_ignores_ascii_case_of_the_tag(
            exclude in prop::collection::vec(pattern(), 0..4),
            tag in tag(),
        ) {
            let (filters, _) = LogsTagFilters::compile(NO_PATTERNS, &exclude);
            prop_assert_eq!(filters.retains(&tag), filters.retains(&tag.to_ascii_uppercase()));
            prop_assert_eq!(filters.retains(&tag), filters.retains(&tag.to_ascii_lowercase()));
        }
    }
}
