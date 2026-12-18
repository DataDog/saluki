//! Pure DogStatsD metric-name mapper kernel.
//!
//! Compiles wildcard and regular-expression mapping profiles and expands capture groups into rewritten metric names
//! and extracted tags.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use saluki_core::data_model::{
    event::metric::Metric,
    tags::{SharedTagSet, TagSet},
};
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use serde::{Deserialize, Serialize};
use stringtheory::MetaString;

const MATCH_TYPE_WILDCARD: &str = "wildcard";
const MATCH_TYPE_REGEX: &str = "regex";

static ALLOWED_WILDCARD_MATCH_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9\-_*.]+$").expect("allowed wildcard pattern regex should be valid"));

/// Configuration for a DogStatsD metric mapping profile.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DogStatsDMapperProfile {
    /// Profile name used in configuration errors.
    pub name: String,

    /// Metric-name prefix this profile applies to (`"*"` matches every metric).
    pub prefix: String,

    /// Metric mappings evaluated in order for this profile.
    pub mappings: Vec<DogStatsDMetricMapping>,
}

/// Configuration for a single metric mapping in a [`DogStatsDMapperProfile`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DogStatsDMetricMapping {
    /// Pattern matched against the incoming metric name.
    pub metric_match: String,

    /// Pattern type: `"wildcard"`, `"regex"`, or empty for the default wildcard behavior.
    pub match_type: String,

    /// Metric name template emitted after a match.
    pub name: String,

    /// Tag key-to-template pairs emitted after expanding capture groups.
    pub tags: HashMap<String, String>,
}

/// Outcome of matching a metric name against a compiled [`MapperKernel`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MappedMetricName {
    /// Expanded target metric name.
    pub name: MetaString,

    /// Extracted tags expanded from capture groups.
    pub extra_tags: SharedTagSet,
}

#[derive(Clone)]
struct CompiledProfile {
    prefix: String,
    is_catchall: bool,
    mappings: Vec<CompiledMapping>,
}

#[derive(Clone)]
enum WildcardSegment {
    Literal(String),
    SingleWildcard { prefix: String, suffix: String },
}

#[derive(Clone)]
enum TemplatePart {
    Literal(String),
    Capture(usize),
}

#[derive(Clone)]
struct CompiledTemplate {
    parts: Vec<TemplatePart>,
}

impl CompiledTemplate {
    fn parse(template: &str) -> Option<Self> {
        let bytes = template.as_bytes();
        let mut parts = Vec::new();
        let mut lit = String::new();
        let mut i = 0;

        while i < bytes.len() {
            if bytes[i] != b'$' {
                let start = i;
                while i < bytes.len() && bytes[i] != b'$' {
                    i += 1;
                }
                lit.push_str(&template[start..i]);
                continue;
            }

            // `bytes[i] == b'$'`
            if i + 1 >= bytes.len() {
                lit.push('$');
                break;
            }

            if bytes[i + 1] == b'$' {
                lit.push('$');
                i += 2;
                continue;
            }

            if bytes[i + 1] == b'{' {
                let Some(close_rel) = bytes[i + 2..].iter().position(|&b| b == b'}') else {
                    // Unclosed brace — let regex crate handle exact expansion semantics.
                    return None;
                };
                let inner = &template[i + 2..i + 2 + close_rel];
                if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) {
                    let idx = inner.parse::<usize>().ok()?;
                    if !lit.is_empty() {
                        parts.push(TemplatePart::Literal(std::mem::take(&mut lit)));
                    }
                    parts.push(TemplatePart::Capture(idx));
                    i = i + 2 + close_rel + 1;
                    continue;
                }
                return None;
            }

            // Unbraced `$ident`: regex::Captures::expand reads `[0-9A-Za-z_]+`.
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end == start {
                // Bare `$` before non-ident byte is emitted verbatim by `regex::Captures::expand`.
                lit.push('$');
                i += 1;
                continue;
            }
            let ident = &template[start..end];
            if ident.bytes().all(|b| b.is_ascii_digit()) {
                let idx = ident.parse::<usize>().ok()?;
                if !lit.is_empty() {
                    parts.push(TemplatePart::Literal(std::mem::take(&mut lit)));
                }
                parts.push(TemplatePart::Capture(idx));
                i = end;
            } else {
                // Named capture group — fall back to `Regex`.
                return None;
            }
        }

        if !lit.is_empty() {
            parts.push(TemplatePart::Literal(lit));
        }

        Some(Self { parts })
    }

    #[inline]
    fn expand_into_string(&self, full: &str, captures: &[&str], dst: &mut String) {
        for part in &self.parts {
            match part {
                TemplatePart::Literal(s) => dst.push_str(s),
                TemplatePart::Capture(0) => dst.push_str(full),
                TemplatePart::Capture(idx) => {
                    if let Some(cap) = captures.get(*idx - 1) {
                        dst.push_str(cap);
                    }
                }
            }
        }
    }

    /// Tries to append expanded UTF-8 bytes into `buf[pos..]`, returning the new length or `None` on overflow.
    #[inline]
    fn expand_into_buf(&self, full: &str, captures: &[&str], buf: &mut [u8], mut pos: usize) -> Option<usize> {
        for part in &self.parts {
            let chunk: &str = match part {
                TemplatePart::Literal(s) => s.as_str(),
                TemplatePart::Capture(0) => full,
                TemplatePart::Capture(idx) => match captures.get(*idx - 1) {
                    Some(cap) => cap,
                    None => continue,
                },
            };
            let end = pos.checked_add(chunk.len())?;
            if end > buf.len() {
                return None;
            }
            buf[pos..end].copy_from_slice(chunk.as_bytes());
            pos = end;
        }
        Some(pos)
    }
}

#[derive(Clone)]
struct WildcardMatcher {
    segments: Vec<WildcardSegment>,
    name_template: CompiledTemplate,
    /// `(preformatted "key:", value_template)` pairs.
    tag_templates: Vec<(String, CompiledTemplate)>,
}

impl WildcardMatcher {
    fn try_compile(pattern: &str, name: &str, tags: &HashMap<String, String>) -> Option<Self> {
        let mut segments = Vec::new();
        let mut capture_count = 0usize;
        for seg in pattern.split('.') {
            let star_count = seg.bytes().filter(|&b| b == b'*').count();
            match star_count {
                0 => segments.push(WildcardSegment::Literal(seg.to_string())),
                1 => {
                    let pos = seg.find('*').expect("star_count == 1");
                    segments.push(WildcardSegment::SingleWildcard {
                        prefix: seg[..pos].to_string(),
                        suffix: seg[pos + 1..].to_string(),
                    });
                    capture_count += 1;
                }
                _ => return None,
            }
        }
        if capture_count > 16 {
            return None;
        }

        let name_template = CompiledTemplate::parse(name)?;
        let mut tag_templates = Vec::with_capacity(tags.len());
        for (key, value_expr) in tags {
            let tpl = CompiledTemplate::parse(value_expr)?;
            let mut key_colon = String::with_capacity(key.len() + 1);
            key_colon.push_str(key);
            key_colon.push(':');
            tag_templates.push((key_colon, tpl));
        }

        Some(Self {
            segments,
            name_template,
            tag_templates,
        })
    }

    #[inline]
    fn match_captures<'a>(&self, metric_name: &'a str, out: &mut [&'a str; 16]) -> Option<usize> {
        let mut cap_len = 0usize;
        let mut split = metric_name.split('.');
        for expected in &self.segments {
            let actual = split.next()?;
            match expected {
                WildcardSegment::Literal(lit) => {
                    if actual != lit.as_str() {
                        return None;
                    }
                }
                WildcardSegment::SingleWildcard { prefix, suffix } => {
                    let min_len = prefix.len() + suffix.len();
                    if actual.len() < min_len
                        || !actual.starts_with(prefix.as_str())
                        || !actual.ends_with(suffix.as_str())
                    {
                        return None;
                    }
                    out[cap_len] = &actual[prefix.len()..actual.len() - suffix.len()];
                    cap_len += 1;
                }
            }
        }
        if split.next().is_some() {
            return None;
        }
        Some(cap_len)
    }
}

#[derive(Clone)]
enum CompiledMapping {
    Wildcard(WildcardMatcher),
    Regex {
        name: String,
        tags: Vec<(String, String)>,
        regex: Regex,
    },
}

/// Pure compiled DogStatsD metric mapper kernel.
#[derive(Clone, Default)]
pub struct MapperKernel {
    profiles: Vec<CompiledProfile>,
}

impl MapperKernel {
    /// Validates and compiles `profiles` into a [`MapperKernel`].
    ///
    /// # Errors
    ///
    /// Returns an error describing the first invalid profile or mapping.
    pub fn compile(profiles: &[DogStatsDMapperProfile]) -> Result<Self, GenericError> {
        let mut compiled = Vec::with_capacity(profiles.len());
        for (profile_index, config_profile) in profiles.iter().enumerate() {
            if config_profile.name.is_empty() {
                return Err(generic_error!("missing profile name {}", profile_index));
            }
            if config_profile.prefix.is_empty() {
                return Err(generic_error!("missing prefix for profile: {}", config_profile.name));
            }

            let mut mappings = Vec::with_capacity(config_profile.mappings.len());
            for (mapping_index, mapping) in config_profile.mappings.iter().enumerate() {
                let match_type = match mapping.match_type.as_str() {
                    "" | MATCH_TYPE_WILDCARD => MATCH_TYPE_WILDCARD,
                    MATCH_TYPE_REGEX => MATCH_TYPE_REGEX,
                    unknown => {
                        return Err(generic_error!(
                            "profile: {}, mapping num {}: invalid match type `{}`, expected `wildcard` or `regex`",
                            config_profile.name,
                            mapping_index,
                            unknown,
                        ))
                    }
                };
                if mapping.name.is_empty() {
                    return Err(generic_error!(
                        "profile: {}, mapping num {}: name is required",
                        config_profile.name,
                        mapping_index
                    ));
                }
                if mapping.metric_match.is_empty() {
                    return Err(generic_error!(
                        "profile: {}, mapping num {}: match is required",
                        config_profile.name,
                        mapping_index
                    ));
                }
                // Always validate pattern rules via `build_regex` so invalid wildcard/regex configs error identically.
                let regex = build_regex(&mapping.metric_match, match_type)?;
                if match_type == MATCH_TYPE_WILDCARD {
                    if let Some(wc) = WildcardMatcher::try_compile(&mapping.metric_match, &mapping.name, &mapping.tags)
                    {
                        mappings.push(CompiledMapping::Wildcard(wc));
                        continue;
                    }
                }
                let tags = mapping.tags.iter().map(|(k, v)| (format!("{k}:"), v.clone())).collect();
                mappings.push(CompiledMapping::Regex {
                    name: mapping.name.clone(),
                    tags,
                    regex,
                });
            }

            compiled.push(CompiledProfile {
                is_catchall: config_profile.prefix == "*",
                prefix: config_profile.prefix.clone(),
                mappings,
            });
        }

        Ok(Self { profiles: compiled })
    }

    /// Returns `true` when no mapping profiles are active.
    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    /// Attempts to match `metric_name` against the compiled profiles and expand the first match.
    pub fn match_name(&self, metric_name: &str) -> Option<MappedMetricName> {
        if self.profiles.is_empty() {
            return None;
        }

        let mut new_name = String::new();
        let mut expanded_tag_value = String::new();
        let mut cap_slots = [""; 16];

        for profile in &self.profiles {
            if !profile.is_catchall && !metric_name.starts_with(&profile.prefix) {
                continue;
            }

            for mapping in &profile.mappings {
                match mapping {
                    CompiledMapping::Wildcard(wc) => {
                        if let Some(cap_len) = wc.match_captures(metric_name, &mut cap_slots) {
                            let caps = &cap_slots[..cap_len];
                            new_name.clear();
                            wc.name_template.expand_into_string(metric_name, caps, &mut new_name);

                            let mut extra_tags = TagSet::with_capacity(wc.tag_templates.len());
                            for (key_colon, tpl) in &wc.tag_templates {
                                expanded_tag_value.clear();
                                expanded_tag_value.push_str(key_colon);
                                tpl.expand_into_string(metric_name, caps, &mut expanded_tag_value);
                                extra_tags.insert_tag(expanded_tag_value.as_str());
                            }

                            return Some(MappedMetricName {
                                name: MetaString::from(new_name),
                                extra_tags: extra_tags.into_shared(),
                            });
                        }
                    }
                    CompiledMapping::Regex { name, tags, regex } => {
                        if let Some(captures) = regex.captures(metric_name) {
                            new_name.clear();
                            captures.expand(name, &mut new_name);

                            let mut extra_tags = TagSet::with_capacity(tags.len());
                            for (key_colon, tag_value_expr) in tags {
                                expanded_tag_value.clear();
                                expanded_tag_value.push_str(key_colon);
                                captures.expand(tag_value_expr, &mut expanded_tag_value);

                                extra_tags.insert_tag(expanded_tag_value.as_str());
                            }

                            return Some(MappedMetricName {
                                name: MetaString::from(new_name),
                                extra_tags: extra_tags.into_shared(),
                            });
                        }
                    }
                }
            }
        }

        None
    }

    /// Rewrites `metric` in place if its name matches a compiled profile.
    ///
    /// Returns `true` if `metric` was remapped.
    pub fn apply(&self, metric: &mut Metric) -> bool {
        if self.profiles.is_empty() {
            return false;
        }

        let metric_name = metric.context().name();
        let mut cap_slots = [""; 16];

        for profile in &self.profiles {
            if !profile.is_catchall && !metric_name.starts_with(&profile.prefix) {
                continue;
            }

            for mapping in &profile.mappings {
                match mapping {
                    CompiledMapping::Wildcard(wc) => {
                        let Some(cap_len) = wc.match_captures(metric_name, &mut cap_slots) else {
                            continue;
                        };
                        let caps = &cap_slots[..cap_len];

                        let mut name_stack = [0u8; 512];
                        let mut name_heap = String::new();
                        let new_name: &str =
                            match wc.name_template.expand_into_buf(metric_name, caps, &mut name_stack, 0) {
                                Some(len) => simdutf8::basic::from_utf8(&name_stack[..len]).expect("valid UTF-8"),
                                None => {
                                    wc.name_template.expand_into_string(metric_name, caps, &mut name_heap);
                                    name_heap.as_str()
                                }
                            };

                        let new_context = if wc.tag_templates.is_empty() {
                            metric.context().with_name_str(new_name)
                        } else if wc.tag_templates.len() <= 16 {
                            let mut tags_stack = [0u8; 512];
                            let mut ranges = [(0usize, 0usize); 16];
                            let mut pos = 0usize;
                            let mut count = 0usize;
                            let mut fit = true;

                            for (key_colon, tpl) in &wc.tag_templates {
                                let start = pos;
                                let Some(after_key) =
                                    pos.checked_add(key_colon.len()).filter(|&e| e <= tags_stack.len())
                                else {
                                    fit = false;
                                    break;
                                };
                                tags_stack[pos..after_key].copy_from_slice(key_colon.as_bytes());
                                let Some(end) = tpl.expand_into_buf(metric_name, caps, &mut tags_stack, after_key)
                                else {
                                    fit = false;
                                    break;
                                };
                                ranges[count] = (start, end);
                                count += 1;
                                pos = end;
                            }

                            if fit {
                                let tags_str = simdutf8::basic::from_utf8(&tags_stack[..pos]).expect("valid UTF-8");
                                // Deduplicate extracted tags (matching `TagSet::insert_tag` semantics).
                                let mut dedup_ranges = [(0usize, 0usize); 16];
                                let mut dedup_count = 0usize;
                                for &(start, end) in &ranges[..count] {
                                    let candidate = &tags_str[start..end];
                                    if !dedup_ranges[..dedup_count]
                                        .iter()
                                        .any(|&(s, e)| &tags_str[s..e] == candidate)
                                    {
                                        dedup_ranges[dedup_count] = (start, end);
                                        dedup_count += 1;
                                    }
                                }
                                let extra_iter = dedup_ranges[..dedup_count].iter().map(|&(s, e)| &tags_str[s..e]);
                                metric.context().with_name_and_extra_tags(new_name, extra_iter)
                            } else {
                                let mut extra_tags = TagSet::with_capacity(wc.tag_templates.len());
                                let mut expanded = String::new();
                                for (key_colon, tpl) in &wc.tag_templates {
                                    expanded.clear();
                                    expanded.push_str(key_colon);
                                    tpl.expand_into_string(metric_name, caps, &mut expanded);
                                    extra_tags.insert_tag(expanded.as_str());
                                }
                                metric
                                    .context()
                                    .with_name_and_extra_tags(new_name, (&extra_tags).into_iter().map(|t| t.as_str()))
                            }
                        } else {
                            let mut extra_tags = TagSet::with_capacity(wc.tag_templates.len());
                            let mut expanded = String::new();
                            for (key_colon, tpl) in &wc.tag_templates {
                                expanded.clear();
                                expanded.push_str(key_colon);
                                tpl.expand_into_string(metric_name, caps, &mut expanded);
                                extra_tags.insert_tag(expanded.as_str());
                            }
                            metric
                                .context()
                                .with_name_and_extra_tags(new_name, (&extra_tags).into_iter().map(|t| t.as_str()))
                        };

                        *metric.context_mut() = new_context;
                        return true;
                    }
                    CompiledMapping::Regex { name, tags, regex } => {
                        let Some(captures) = regex.captures(metric_name) else {
                            continue;
                        };
                        let mut new_name = String::new();
                        captures.expand(name, &mut new_name);
                        let new_context = if tags.is_empty() {
                            metric.context().with_name_str(&new_name)
                        } else {
                            let mut extra_tags = TagSet::with_capacity(tags.len());
                            let mut expanded = String::new();
                            for (key_colon, tag_value_expr) in tags {
                                expanded.clear();
                                expanded.push_str(key_colon);
                                captures.expand(tag_value_expr, &mut expanded);
                                extra_tags.insert_tag(expanded.as_str());
                            }
                            metric
                                .context()
                                .with_name_and_extra_tags(&new_name, (&extra_tags).into_iter().map(|t| t.as_str()))
                        };
                        *metric.context_mut() = new_context;
                        return true;
                    }
                }
            }
        }

        false
    }
}

fn build_regex(match_re: &str, match_type: &str) -> Result<Regex, GenericError> {
    let mut pattern = match_re.to_owned();
    if match_type == MATCH_TYPE_WILDCARD {
        if !ALLOWED_WILDCARD_MATCH_PATTERN.is_match(&pattern) {
            return Err(generic_error!(
                "invalid wildcard match pattern `{}`, it does not match allowed match regex `{}`",
                pattern,
                ALLOWED_WILDCARD_MATCH_PATTERN.as_str()
            ));
        }
        if pattern.contains("**") {
            return Err(generic_error!(
                "invalid wildcard match pattern `{}`, it should not contain consecutive `*`",
                pattern
            ));
        }
        pattern = pattern.replace('.', "\\.");
        pattern = pattern.replace('*', "([^.]*)");
    }

    let final_pattern = format!("^{}$", pattern);

    Regex::new(&final_pattern).with_error_context(|| {
        format!(
            "Failed to compile regular expression `{}` for `{}` match type",
            final_pattern, match_type
        )
    })
}

#[cfg(test)]
mod tests {
    use saluki_core::data_model::{event::metric::context::Context, tags::Tag};

    use super::*;

    #[test]
    fn wildcard_mapping_rewrites_name_and_extracts_tags() {
        let profiles = vec![DogStatsDMapperProfile {
            name: "test".to_string(),
            prefix: "test.".to_string(),
            mappings: vec![DogStatsDMetricMapping {
                metric_match: "test.job.*.duration".to_string(),
                match_type: "wildcard".to_string(),
                name: "test.job.duration".to_string(),
                tags: HashMap::from([("job".to_string(), "$1".to_string())]),
            }],
        }];

        let kernel = MapperKernel::compile(&profiles).expect("valid profile");
        let mut metric = Metric::gauge(
            Context::from_static_parts("test.job.ingest.duration", &["env:prod"]),
            1.0,
        );

        assert!(kernel.apply(&mut metric));
        assert_eq!(metric.context().name(), "test.job.duration");
        assert!(metric.context().tags().has_tag(Tag::from("job:ingest")));
        assert!(metric.context().tags().has_tag(Tag::from("env:prod")));
    }

    #[test]
    fn rejects_invalid_wildcard_pattern() {
        let profiles = vec![DogStatsDMapperProfile {
            name: "bad".to_string(),
            prefix: "test.".to_string(),
            mappings: vec![DogStatsDMetricMapping {
                metric_match: "test.**".to_string(),
                match_type: "wildcard".to_string(),
                name: "test.out".to_string(),
                tags: HashMap::new(),
            }],
        }];

        assert!(MapperKernel::compile(&profiles).is_err());
    }

    #[test]
    fn wildcard_matcher_matches_regex_oracle_across_edge_cases() {
        // Construct a reference regex-only kernel for any wildcard profile so every pattern, template, capture edge
        // case, tag count, and stack-overflow length is differentially checked against `regex::Regex`.
        fn compile_regex_only(profiles: &[DogStatsDMapperProfile]) -> MapperKernel {
            let compiled = profiles
                .iter()
                .map(|p| CompiledProfile {
                    is_catchall: p.prefix == "*",
                    prefix: p.prefix.clone(),
                    mappings: p
                        .mappings
                        .iter()
                        .map(|m| CompiledMapping::Regex {
                            name: m.name.clone(),
                            tags: m.tags.iter().map(|(k, v)| (format!("{k}:"), v.clone())).collect(),
                            regex: build_regex(&m.metric_match, MATCH_TYPE_WILDCARD).expect("valid wildcard"),
                        })
                        .collect(),
                })
                .collect();
            MapperKernel { profiles: compiled }
        }

        let long_seg = "x".repeat(300);
        let many_tags: HashMap<String, String> = (0..18).map(|i| (format!("t{i}"), "$1".to_string())).collect();

        let cases: Vec<(Vec<DogStatsDMapperProfile>, Vec<String>)> = vec![
            // Partial-segment prefix/suffix wildcards, multiple captures, `$0`, `${1}`, `$$`, out-of-range `$9`, bare `$`.
            (
                vec![DogStatsDMapperProfile {
                    name: "p1".into(),
                    prefix: "*".into(),
                    mappings: vec![
                        DogStatsDMetricMapping {
                            metric_match: "svc.pre*suf.*.end".into(),
                            match_type: "wildcard".into(),
                            name: "out.${1}.$2.$$.$9.$".into(),
                            tags: HashMap::from([
                                ("full".into(), "$0".into()),
                                ("a".into(), "$1".into()),
                                ("b".into(), "${2}_x".into()),
                                ("dup".into(), "$1".into()),
                            ]),
                        },
                        DogStatsDMetricMapping {
                            metric_match: "*.a.*".into(),
                            match_type: "wildcard".into(),
                            name: "leading.$1.$2".into(),
                            tags: HashMap::from([("k".into(), "$1:$2".into())]),
                        },
                        // Fallback case: `$1_named` is a named capture in regex::Captures::expand.
                        DogStatsDMetricMapping {
                            metric_match: "named.*".into(),
                            match_type: "wildcard".into(),
                            name: "named.$1_ident".into(),
                            tags: HashMap::new(),
                        },
                        // Multi-wildcard in one segment -> regex fallback.
                        DogStatsDMetricMapping {
                            metric_match: "multi.a*b*c".into(),
                            match_type: "wildcard".into(),
                            name: "multi.$1.$2".into(),
                            tags: HashMap::from([("m".into(), "$1-$2".into())]),
                        },
                    ],
                }],
                vec![
                    "svc.presuf.mid.end".into(),                    // empty capture 1
                    "svc.preFOOsuf.bar.end".into(),                 // normal match
                    "svc.preFOOsuf..end".into(),                    // empty capture 2
                    "svc.preFOOsuf.a.b.end".into(),                 // too many segments -> miss
                    "svc.preFOO.bar.end".into(),                    // missing suffix -> miss
                    "svc.presu.bar.end".into(),                     // overlap prefix/suffix -> miss
                    ".a.".into(),                                   // leading/trailing empty segments
                    "x.a.y".into(),                                 // normal leading wildcard
                    "x.a.y.z".into(),                               // extra segment -> miss
                    "named.foo".into(),                             // named capture fallback
                    "multi.a1b2c".into(),                           // multi-* per segment fallback
                    format!("svc.pre{long_seg}suf.{long_seg}.end"), // >512B expanded name + tag buffer overflow
                ],
            ),
            // >16 extracted tags (exercises heap fallback in `WildcardMatcher` apply path).
            (
                vec![DogStatsDMapperProfile {
                    name: "many".into(),
                    prefix: "many.".into(),
                    mappings: vec![DogStatsDMetricMapping {
                        metric_match: "many.*".into(),
                        match_type: "wildcard".into(),
                        name: "many.out".into(),
                        tags: many_tags,
                    }],
                }],
                vec!["many.val".into(), "many.val.extra".into(), "other.val".into()],
            ),
        ];

        for (profiles, inputs) in cases {
            let fast = MapperKernel::compile(&profiles).expect("fast compile");
            let oracle = compile_regex_only(&profiles);

            for input in &inputs {
                // 1. Differential `match_name`.
                assert_eq!(
                    fast.match_name(input),
                    oracle.match_name(input),
                    "match_name mismatch for input `{input}`"
                );

                // 2. Differential `apply` on context with base tags AND pre-existing overlay addition.
                let mut base_ctx = Context::from_parts(input.as_str(), TagSet::from_iter([Tag::from("env:prod")]));
                base_ctx.mutate_tags(|t| t.insert_tag("env:override"));
                let mut m_fast = Metric::gauge(base_ctx.clone(), 1.0);
                let mut m_oracle = Metric::gauge(base_ctx, 1.0);

                let r_fast = fast.apply(&mut m_fast);
                let r_oracle = oracle.apply(&mut m_oracle);
                assert_eq!(r_fast, r_oracle, "apply bool mismatch for input `{input}`");
                assert_eq!(
                    m_fast.context(),
                    m_oracle.context(),
                    "apply ContextKey mismatch for input `{input}`"
                );
                assert_eq!(
                    m_fast.context().name(),
                    m_oracle.context().name(),
                    "apply name mismatch for input `{input}`"
                );
                let mut fast_tags: Vec<&str> = m_fast.context().tags().into_iter().collect();
                let mut oracle_tags: Vec<&str> = m_oracle.context().tags().into_iter().collect();
                fast_tags.sort_unstable();
                oracle_tags.sort_unstable();
                assert_eq!(fast_tags, oracle_tags, "apply tags mismatch for input `{input}`");
            }
        }
    }
}
