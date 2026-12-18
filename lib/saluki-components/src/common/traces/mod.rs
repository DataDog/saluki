//! Trace helpers shared by the Datadog and OTLP trace pipelines.

use std::borrow::Cow;
use std::time::{Duration, Instant};

use saluki_core::data_model::event::trace::{AttributeValue, PayloadFields};
use saluki_core::data_model::tags::TagSet;
use stringtheory::MetaString;

pub mod normalize;
pub mod rates;

/// Payload or span attribute holding the process tags.
pub(crate) const TAG_PROCESS_TAGS: &str = "_dd.tags.process";

/// Payload or span attribute recording whether the SDK exports its telemetry through OTLP.
pub(crate) const TAG_SDK_OTLP_EXPORT: &str = "_dd.sdk.otlp_export";

/// Formats an attribute value as a string, as the trace-agent does.
pub fn attribute_as_string(value: &AttributeValue) -> Cow<'_, str> {
    match value {
        AttributeValue::String(s) => Cow::Borrowed(s.as_ref()),
        AttributeValue::Bool(b) => Cow::Borrowed(if *b { "true" } else { "false" }),
        AttributeValue::Int(i) => Cow::Owned(i.to_string()),
        AttributeValue::Float(f) => Cow::Owned(format_float(*f)),
        // shortcut: invalid UTF-8 is replaced rather than kept byte for byte as the trace-agent does; keep bytes if a
        // caller forwards the result somewhere that needs them exact.
        AttributeValue::Bytes(b) => String::from_utf8_lossy(b),
        AttributeValue::Array(values) => {
            let values: Vec<_> = values.iter().map(attribute_as_string).collect();
            Cow::Owned(format!("[{}]", values.join(",")))
        }
        AttributeValue::KeyValueList(entries) => {
            let entries: Vec<_> = entries
                .iter()
                .map(|(key, value)| format!("{}={}", key, attribute_as_string(value)))
                .collect();
            Cow::Owned(format!("{{{}}}", entries.join(",")))
        }
    }
}

/// Formats a float as the trace-agent does: the shortest representation that round-trips, never in exponent form.
fn format_float(f: f64) -> String {
    if f.is_infinite() {
        return if f > 0.0 { "+Inf" } else { "-Inf" }.to_string();
    }
    // Rust's `Display` already prints the shortest round-tripping form without an exponent, and `NaN` as the
    // trace-agent does.
    f.to_string()
}

/// The tags the trace-agent keeps its receiver stats under: the tags the receiver resolved for the payload.
///
/// As in the trace-agent, the language and tracer tags come from the request headers rather than the payload body.
/// The trace normalizer and sampler report their counts under these tags.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct TracerTags {
    lang: MetaString,
    lang_version: MetaString,
    lang_vendor: MetaString,
    interpreter: MetaString,
    tracer_version: MetaString,
    endpoint_version: MetaString,
    connection_type: MetaString,
    service: MetaString,
}

impl TracerTags {
    pub(crate) fn from_payload(payload: &PayloadFields) -> Self {
        let receiver = payload.receiver();
        Self {
            lang: receiver.lang.clone(),
            lang_version: receiver.lang_version.clone(),
            lang_vendor: receiver.lang_vendor.clone(),
            interpreter: receiver.interpreter.clone(),
            tracer_version: receiver.tracer_version.clone(),
            endpoint_version: receiver.endpoint_version.clone(),
            connection_type: receiver.connection_type.clone(),
            service: receiver.service.clone(),
        }
    }

    /// Assembles the tag set in the trace-agent's tag order, omitting empty tags as it does, then appends the `extra`
    /// tag, if any, as a name and a value.
    pub(crate) fn tag_set(&self, extra: Option<(&str, &str)>) -> TagSet {
        let mut tag_set = TagSet::with_capacity(9);
        for (name, value) in [
            ("lang", &self.lang),
            ("lang_version", &self.lang_version),
            ("lang_vendor", &self.lang_vendor),
            ("interpreter", &self.interpreter),
            ("tracer_version", &self.tracer_version),
            ("endpoint_version", &self.endpoint_version),
            ("connection_type", &self.connection_type),
            ("service", &self.service),
        ] {
            if !value.is_empty() {
                tag_set.insert_tag(MetaString::from(format!("{}:{}", name, value)));
            }
        }
        if let Some((name, value)) = extra {
            tag_set.insert_tag(MetaString::from(format!("{}:{}", name, value)));
        }
        tag_set
    }
}

/// Returns the interval of a telemetry window that started at `started`, for reporting its counts as rates.
///
/// The trace-agent's counts reach the backend as DogStatsD rates over the flush interval, so trace telemetry reports
/// counts as rates over the window it measured. The interval is rounded to whole seconds, because the encoder sends
/// whole seconds: the backend then recovers the exact count from the rate.
///
/// The interval is never shorter than `window`. DogStatsD flushes every count over its full flush interval, so a short
/// window, such as the final one at shutdown, is reported over a full window too. A shorter interval would turn a few
/// events into a high per-second rate.
pub(crate) fn telemetry_window_interval(started: Instant, window: Duration) -> Duration {
    Duration::from_secs(started.elapsed().as_secs_f64().round() as u64).max(window)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_window_interval_is_at_least_the_window() {
        let window = Duration::from_secs(10);
        // As the final window at shutdown, reported soon after it starts.
        assert_eq!(telemetry_window_interval(Instant::now(), window), window);
        assert_eq!(
            telemetry_window_interval(
                Instant::now().checked_sub(Duration::from_millis(4_200)).unwrap(),
                window
            ),
            window
        );
        // A window that a slow dispatch delays keeps its measured length.
        assert_eq!(
            telemetry_window_interval(
                Instant::now().checked_sub(Duration::from_millis(13_400)).unwrap(),
                window
            ),
            Duration::from_secs(13)
        );
    }
}
