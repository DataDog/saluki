//! The one constructor for the `datadog.trace_agent.*` metrics.
//!
//! ADP emits trace metrics under the names that the Go trace-agent uses. Each of them carries the tags `source:adp` and
//! `version`, so a reader can tell that ADP emitted it, and which ADP version. [`TraceAgentMetric::context`] adds those
//! two tags. It is the only way to build the context of such a metric: no other code names one. A test in this module
//! fails when a string literal outside this file holds a `datadog.trace_agent.` name.
//!
//! The context holds the name and the tags. The caller picks the value type and the host. A histogram builds its
//! aggregate series with `Context::with_name`, which keeps the tags, so all of them carry `source:adp` and `version`.

use saluki_core::data_model::event::metric::context::Context;
use saluki_core::data_model::tags::TagSet;
use stringtheory::MetaString;

/// The `source` tag of every trace-agent metric.
const TAG_SOURCE: &str = "source:adp";

/// The name of a metric that the Go trace-agent emits.
///
/// Only the constants of this type exist, so a metric name that the trace-agent doesn't use can't reach
/// [`TraceAgentMetric::context`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TraceAgentMetric(&'static str);

impl TraceAgentMetric {
    pub(crate) const SAMPLER_SEEN: Self = Self("datadog.trace_agent.sampler.seen");
    pub(crate) const SAMPLER_KEPT: Self = Self("datadog.trace_agent.sampler.kept");
    pub(crate) const SAMPLER_SIZE: Self = Self("datadog.trace_agent.sampler.size");
    pub(crate) const SAMPLER_RARE_HITS: Self = Self("datadog.trace_agent.sampler.rare.hits");
    pub(crate) const SAMPLER_RARE_MISSES: Self = Self("datadog.trace_agent.sampler.rare.misses");
    pub(crate) const SAMPLER_RARE_SHRINKS: Self = Self("datadog.trace_agent.sampler.rare.shrinks");
    pub(crate) const EVENTS_MAX_EPS_MAX_RATE: Self = Self("datadog.trace_agent.events.max_eps.max_rate");
    pub(crate) const EVENTS_MAX_EPS_CURRENT_RATE: Self = Self("datadog.trace_agent.events.max_eps.current_rate");
    pub(crate) const EVENTS_MAX_EPS_SAMPLE_RATE: Self = Self("datadog.trace_agent.events.max_eps.sample_rate");
    pub(crate) const EVENTS_MAX_EPS_REACHED_MAX: Self = Self("datadog.trace_agent.events.max_eps.reached_max");
    pub(crate) const RECEIVER_EVENTS_EXTRACTED: Self = Self("datadog.trace_agent.receiver.events_extracted");
    pub(crate) const RECEIVER_EVENTS_SAMPLED: Self = Self("datadog.trace_agent.receiver.events_sampled");
    pub(crate) const RECEIVER_TRACE: Self = Self("datadog.trace_agent.receiver.trace");
    pub(crate) const RECEIVER_TRACES_RECEIVED: Self = Self("datadog.trace_agent.receiver.traces_received");
    pub(crate) const RECEIVER_TRACES_BYTES: Self = Self("datadog.trace_agent.receiver.traces_bytes");
    pub(crate) const RECEIVER_TRACES_PRIORITY: Self = Self("datadog.trace_agent.receiver.traces_priority");
    pub(crate) const RECEIVER_SPANS_RECEIVED: Self = Self("datadog.trace_agent.receiver.spans_received");
    pub(crate) const RECEIVER_SPANS_DROPPED: Self = Self("datadog.trace_agent.receiver.spans_dropped");
    pub(crate) const RECEIVER_PAYLOAD_ACCEPTED: Self = Self("datadog.trace_agent.receiver.payload_accepted");
    pub(crate) const RECEIVER_PAYLOAD_REFUSED: Self = Self("datadog.trace_agent.receiver.payload_refused");
    pub(crate) const RECEIVER_PAYLOAD_TIMEOUT: Self = Self("datadog.trace_agent.receiver.payload_timeout");
    pub(crate) const RECEIVER_CLIENT_DROPPED_P0_TRACES: Self =
        Self("datadog.trace_agent.receiver.client_dropped_p0_traces");
    pub(crate) const RECEIVER_CLIENT_DROPPED_P0_SPANS: Self =
        Self("datadog.trace_agent.receiver.client_dropped_p0_spans");
    pub(crate) const RECEIVER_ERROR: Self = Self("datadog.trace_agent.receiver.error");
    pub(crate) const RECEIVER_SERVE_TRACES_MS: Self = Self("datadog.trace_agent.receiver.serve_traces_ms");
    pub(crate) const RECEIVER_RATE_RESPONSE_BYTES: Self = Self("datadog.trace_agent.receiver.rate_response_bytes");
    pub(crate) const NORMALIZER_TRACES_DROPPED: Self = Self("datadog.trace_agent.normalizer.traces_dropped");
    pub(crate) const NORMALIZER_SPANS_MALFORMED: Self = Self("datadog.trace_agent.normalizer.spans_malformed");

    /// Returns the metric name, for the tests of the callers.
    #[cfg(test)]
    pub(crate) const fn name(self) -> &'static str {
        self.0
    }

    /// Builds the context of this metric from the tags that the trace-agent puts on it.
    ///
    /// The tags keep their order. The constructor appends `source:adp` and `version`, which is the ADP version that
    /// `datadog.agent.data_plane.running` carries. The `host` is the host of the metric, if it has one.
    pub(crate) fn context(self, mut tags: TagSet, host: Option<MetaString>) -> Context {
        tags.insert_tag(MetaString::from_static(TAG_SOURCE));
        tags.insert_tag(MetaString::from(format!(
            "version:{}",
            saluki_metadata::get_app_details().version().raw()
        )));
        let context = Context::from_parts(MetaString::from_static(self.0), tags);
        match host {
            Some(host) => context.with_host(host),
            None => context,
        }
    }
}

/// Returns the `version` tag that the constructor adds, for the tests of the callers.
#[cfg(test)]
pub(crate) fn version_tag() -> String {
    format!("version:{}", saluki_metadata::get_app_details().version().raw())
}

/// Returns `tags` followed by the two tags that the constructor adds, for the tests of the callers.
#[cfg(test)]
pub(crate) fn with_adp_tags(tags: &[&str]) -> Vec<String> {
    let mut tags: Vec<String> = tags.iter().map(|tag| tag.to_string()).collect();
    tags.extend(["source:adp".to_string(), version_tag()]);
    tags
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::*;

    fn tags_of(context: &Context) -> Vec<String> {
        context.tags().into_iter().map(|tag| tag.to_string()).collect()
    }

    #[test]
    fn context_appends_source_and_version_after_the_existing_tags() {
        // An existing `version` tag, such as the endpoint version of a format error, keeps its place and its value.
        let tracer_version = "version:v0.4";
        let cases: [(&str, &[&str], Option<&str>); 4] = [
            ("no tags", &[], None),
            (
                "tags keep their order",
                &["lang:python", "service:checkout", "reason:x"],
                None,
            ),
            ("a host", &["lang:go"], Some("host-1")),
            ("an existing version tag", &["error:format-error", tracer_version], None),
        ];

        for (case, input, host) in cases {
            let mut tags = TagSet::default();
            for tag in input {
                tags.insert_tag(MetaString::from(*tag));
            }

            let context = TraceAgentMetric::RECEIVER_ERROR.context(tags, host.map(MetaString::from));

            let mut expected: Vec<String> = input.iter().map(|tag| tag.to_string()).collect();
            expected.extend(["source:adp".to_string(), version_tag()]);
            assert_eq!(context.name(), "datadog.trace_agent.receiver.error", "{case}");
            assert_eq!(tags_of(&context), expected, "{case}");
            assert_eq!(context.host(), host, "{case}");
        }
    }

    #[test]
    fn aggregate_series_of_a_histogram_keep_the_tags() {
        let mut tags = TagSet::default();
        tags.insert_tag(MetaString::from("success:true"));
        let context = TraceAgentMetric::RECEIVER_SERVE_TRACES_MS.context(tags, None);

        for suffix in ["avg", "max", "count"] {
            let series = context.with_name(format!("{}.{suffix}", context.name()));
            assert_eq!(
                tags_of(&series),
                ["success:true".to_string(), "source:adp".to_string(), version_tag()],
                "{suffix}"
            );
        }
    }

    /// The Rust files under `dir`, in no particular order.
    fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).expect("the source directory is readable") {
            let path = entry.expect("a directory entry is readable").path();
            if path.is_dir() {
                rust_files(&path, files);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }

    /// Only this file names a trace-agent metric in code. Everything else, tests included, uses the constants of
    /// [`TraceAgentMetric`]. Comments may name a metric.
    #[test]
    fn only_this_file_names_a_trace_agent_metric() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let allowed = source.join("common").join("traces").join("metrics.rs");
        let mut files = Vec::new();
        rust_files(&source, &mut files);
        assert!(files.contains(&allowed), "the scan must see the constructor file");

        let mut offenders = Vec::new();
        for file in files.iter().filter(|file| **file != allowed) {
            let text = fs::read_to_string(file).expect("a source file is readable");
            for (index, line) in text.lines().enumerate() {
                if !line.trim_start().starts_with("//") && line.contains("datadog.trace_agent.") {
                    let file = file.strip_prefix(&source).unwrap_or(file);
                    offenders.push(format!("{}:{}: {}", file.display(), index + 1, line.trim()));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "Name trace-agent metrics through `TraceAgentMetric` in common/traces/metrics.rs:\n{}",
            offenders.join("\n")
        );
    }
}
