//! The `detailed` text of a received OTLP export request.
//!
//! Every message is written by a function that unpacks all of its fields with no `..` rest pattern, and every enum
//! of alternatives is matched with no wildcard arm. When the OTLP definitions gain a field or a variant, this module
//! stops compiling until the new item is written. A derived `Debug` would print it without notice, and this writer
//! can't.
//!
//! The layout is one `name: value` line for each field, indented under the message that holds it. A repeated message
//! field writes `name[index]:` for each item. Every field is always written, so an absent value reads as `none`, `[]`
//! or `<0 bytes>` and is never mistaken for a field the writer forgot.

use std::borrow::Cow;
use std::fmt::{self, Display, Write as _};

use otlp_protos::opentelemetry::proto::collector::logs::v1::ExportLogsServiceRequest;
use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use otlp_protos::opentelemetry::proto::collector::trace::v1::ExportTraceServiceRequest;
use otlp_protos::opentelemetry::proto::common::v1::{
    any_value::Value as AnyValueKind, AnyValue, ArrayValue, EntityRef, InstrumentationScope, KeyValue, KeyValueList,
};
use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs, SeverityNumber};
use otlp_protos::opentelemetry::proto::metrics::v1::{
    exemplar::Value as ExemplarValue, exponential_histogram_data_point::Buckets, metric::Data as MetricData,
    number_data_point::Value as NumberValue, summary_data_point::ValueAtQuantile, AggregationTemporality, Exemplar,
    ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Histogram, HistogramDataPoint, Metric, NumberDataPoint,
    ResourceMetrics, ScopeMetrics, Sum, Summary, SummaryDataPoint,
};
use otlp_protos::opentelemetry::proto::resource::v1::Resource;
use otlp_protos::opentelemetry::proto::trace::v1::{
    span::{Event, Link, SpanKind},
    status::StatusCode,
    ResourceSpans, ScopeSpans, Span, Status,
};

use crate::common::otlp::traces::transform::bytes_to_hex_lowercase;

/// The most bytes of a byte value that are written as hex.
///
/// A trace ID is 16 bytes and a span ID is 8, and a short hash or token fits too. A larger value is written as
/// `<N bytes>`, so a `bytes_value` attribute or log body can't expand a request's output.
const MAX_HEX_BYTES: usize = 64;

/// Spaces of indentation for each level of nesting.
const INDENT: usize = 2;

/// Writes every field of a metrics export request.
pub(super) fn write_metrics(output: &mut String, request: &ExportMetricsServiceRequest) -> fmt::Result {
    let ExportMetricsServiceRequest { resource_metrics } = request;
    Detail::new(output).items("resource_metrics", resource_metrics, write_resource_metrics)
}

/// Writes every field of a logs export request.
pub(super) fn write_logs(output: &mut String, request: &ExportLogsServiceRequest) -> fmt::Result {
    let ExportLogsServiceRequest { resource_logs } = request;
    Detail::new(output).items("resource_logs", resource_logs, write_resource_logs)
}

/// Writes every field of a traces export request.
pub(super) fn write_traces(output: &mut String, request: &ExportTraceServiceRequest) -> fmt::Result {
    let ExportTraceServiceRequest { resource_spans } = request;
    Detail::new(output).items("resource_spans", resource_spans, write_resource_spans)
}

/// A writer of `name: value` lines at one level of nesting.
struct Detail<'a> {
    output: &'a mut String,
    depth: usize,
}

impl<'a> Detail<'a> {
    fn new(output: &'a mut String) -> Self {
        Self { output, depth: 0 }
    }

    /// Starts a new indented line.
    fn line(&mut self) -> fmt::Result {
        write!(self.output, "\n{:1$}", "", self.depth * INDENT)
    }

    /// Writes a field with a value that's already readable text.
    fn field(&mut self, name: &str, value: impl Display) -> fmt::Result {
        self.line()?;
        write!(self.output, "{name}: {value}")
    }

    /// Writes a string field, quoted and escaped.
    fn text(&mut self, name: &str, value: &str) -> fmt::Result {
        self.field(name, Quoted(value))
    }

    /// Writes a byte field as hex, or as `<N bytes>` when it's large.
    fn bytes(&mut self, name: &str, value: &[u8]) -> fmt::Result {
        self.field(name, Bytes(value))
    }

    /// Writes a field of an enum type as its proto name, or as its number when the proto doesn't define it.
    fn enumeration<E: TryFrom<i32>>(
        &mut self, name: &str, value: i32, proto_name: fn(&E) -> &'static str,
    ) -> fmt::Result {
        let text = match E::try_from(value) {
            Ok(variant) => Cow::Borrowed(proto_name(&variant)),
            Err(_) => Cow::Owned(value.to_string()),
        };
        self.field(name, text)
    }

    /// Writes a header line, then the fields of `body` one level deeper.
    fn nested(&mut self, name: impl Display, body: impl FnOnce(&mut Detail<'_>) -> fmt::Result) -> fmt::Result {
        self.line()?;
        write!(self.output, "{name}:")?;
        body(&mut Detail {
            output: &mut *self.output,
            depth: self.depth + 1,
        })
    }

    /// Writes each message of a repeated field as `name[index]:`.
    fn items<T>(&mut self, name: &str, items: &[T], write: fn(&mut Detail<'_>, &T) -> fmt::Result) -> fmt::Result {
        if items.is_empty() {
            return self.field(name, "[]");
        }
        for (index, item) in items.iter().enumerate() {
            self.nested(format_args!("{name}[{index}]"), |detail| write(detail, item))?;
        }
        Ok(())
    }

    /// Writes an optional message field, or `none` when it's absent.
    fn optional<T>(
        &mut self, name: &str, value: &Option<T>, write: fn(&mut Detail<'_>, &T) -> fmt::Result,
    ) -> fmt::Result {
        match value {
            Some(value) => self.nested(name, |detail| write(detail, value)),
            None => self.field(name, "none"),
        }
    }

    /// Writes the attributes of a message, one `key=value` line each.
    fn attributes(&mut self, name: &str, attributes: &[KeyValue]) -> fmt::Result {
        if attributes.is_empty() {
            return self.field(name, "[]");
        }
        self.nested(name, |detail| {
            for attribute in attributes {
                detail.line()?;
                write!(detail.output, "{}", Pair(attribute))?;
            }
            Ok(())
        })
    }
}

/// A string in quotes, escaped so that one string can't pass for the syntax around it or for several strings.
///
/// The quote and the backslash are escaped along with the control characters and the line separators. A string that
/// holds a backslash and an `n` therefore reads differently from one that holds a newline, and a string can't close
/// its own quote early.
struct Quoted<'a>(&'a str);

impl Display for Quoted<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:?}", self.0)
    }
}

/// An attribute key: written as is when it's plain, and quoted otherwise.
///
/// A key sits in the middle of the `key=value` syntax, so one that holds a separator, a bracket, a quote, a backslash,
/// whitespace or a control character is quoted. Without that, the key `a=1, b` with the value `2` would read as the two
/// pairs `a=1` and `b=2`.
struct Key<'a>(&'a str);

impl Display for Key<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let is_plain = |c: char| {
            !c.is_whitespace() && !c.is_control() && !matches!(c, '=' | ',' | '{' | '}' | '[' | ']' | '"' | '\\')
        };
        if !self.0.is_empty() && self.0.chars().all(is_plain) {
            formatter.write_str(self.0)
        } else {
            write!(formatter, "{}", Quoted(self.0))
        }
    }
}

/// A byte value: lowercase hex, or `<N bytes>` when it's empty or larger than [`MAX_HEX_BYTES`].
struct Bytes<'a>(&'a [u8]);

impl Display for Bytes<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() || self.0.len() > MAX_HEX_BYTES {
            write!(formatter, "<{} bytes>", self.0.len())
        } else {
            formatter.write_str(&bytes_to_hex_lowercase(self.0))
        }
    }
}

/// An optional number, or `none`.
struct Maybe<T>(Option<T>);

impl<T: fmt::Debug> Display for Maybe<T> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(value) => write!(formatter, "{value:?}"),
            None => formatter.write_str("none"),
        }
    }
}

/// A list of strings, each quoted and escaped.
struct Strings<'a>(&'a [String]);

impl Display for Strings<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_char('[')?;
        for (index, text) in self.0.iter().enumerate() {
            if index > 0 {
                formatter.write_str(", ")?;
            }
            write!(formatter, "{}", Quoted(text))?;
        }
        formatter.write_char(']')
    }
}

/// An attribute as `key=value`.
struct Pair<'a>(&'a KeyValue);

impl Display for Pair<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let KeyValue { key, value } = self.0;
        write!(formatter, "{}={}", Key(key), Value(value.as_ref()))
    }
}

/// An attribute or body value, on one line.
///
/// Strings are quoted, so that `"1"` and `1` read differently. Arrays are written as `[a, b]` and key-value lists as
/// `{key=a, other=b}`.
struct Value<'a>(Option<&'a AnyValue>);

impl Display for Value<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.0 {
            Some(AnyValue { value: Some(kind) }) => kind,
            Some(AnyValue { value: None }) | None => return formatter.write_str("none"),
        };
        match kind {
            AnyValueKind::StringValue(text) => write!(formatter, "{}", Quoted(text)),
            AnyValueKind::BoolValue(value) => write!(formatter, "{value}"),
            AnyValueKind::IntValue(value) => write!(formatter, "{value}"),
            AnyValueKind::DoubleValue(value) => write!(formatter, "{value:?}"),
            AnyValueKind::BytesValue(bytes) => write!(formatter, "{}", Bytes(bytes)),
            AnyValueKind::ArrayValue(ArrayValue { values }) => {
                formatter.write_char('[')?;
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{}", Value(Some(value)))?;
                }
                formatter.write_char(']')
            }
            AnyValueKind::KvlistValue(KeyValueList { values }) => {
                formatter.write_char('{')?;
                for (index, pair) in values.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    write!(formatter, "{}", Pair(pair))?;
                }
                formatter.write_char('}')
            }
        }
    }
}

fn write_resource(detail: &mut Detail<'_>, resource: &Resource) -> fmt::Result {
    let Resource {
        attributes,
        dropped_attributes_count,
        entity_refs,
    } = resource;
    detail.attributes("attributes", attributes)?;
    detail.field("dropped_attributes_count", dropped_attributes_count)?;
    detail.items("entity_refs", entity_refs, write_entity_ref)
}

fn write_entity_ref(detail: &mut Detail<'_>, entity_ref: &EntityRef) -> fmt::Result {
    let EntityRef {
        schema_url,
        r#type,
        id_keys,
        description_keys,
    } = entity_ref;
    detail.text("schema_url", schema_url)?;
    detail.text("type", r#type)?;
    detail.field("id_keys", Strings(id_keys))?;
    detail.field("description_keys", Strings(description_keys))
}

fn write_scope(detail: &mut Detail<'_>, scope: &InstrumentationScope) -> fmt::Result {
    let InstrumentationScope {
        name,
        version,
        attributes,
        dropped_attributes_count,
    } = scope;
    detail.text("name", name)?;
    detail.text("version", version)?;
    detail.attributes("attributes", attributes)?;
    detail.field("dropped_attributes_count", dropped_attributes_count)
}

fn write_resource_spans(detail: &mut Detail<'_>, resource_spans: &ResourceSpans) -> fmt::Result {
    let ResourceSpans {
        resource,
        scope_spans,
        schema_url,
    } = resource_spans;
    detail.optional("resource", resource, write_resource)?;
    detail.items("scope_spans", scope_spans, write_scope_spans)?;
    detail.text("schema_url", schema_url)
}

fn write_scope_spans(detail: &mut Detail<'_>, scope_spans: &ScopeSpans) -> fmt::Result {
    let ScopeSpans {
        scope,
        spans,
        schema_url,
    } = scope_spans;
    detail.optional("scope", scope, write_scope)?;
    detail.items("spans", spans, write_span)?;
    detail.text("schema_url", schema_url)
}

fn write_span(detail: &mut Detail<'_>, span: &Span) -> fmt::Result {
    let Span {
        trace_id,
        span_id,
        trace_state,
        parent_span_id,
        flags,
        name,
        kind,
        start_time_unix_nano,
        end_time_unix_nano,
        attributes,
        dropped_attributes_count,
        events,
        dropped_events_count,
        links,
        dropped_links_count,
        status,
    } = span;
    detail.bytes("trace_id", trace_id)?;
    detail.bytes("span_id", span_id)?;
    detail.text("trace_state", trace_state)?;
    detail.bytes("parent_span_id", parent_span_id)?;
    detail.field("flags", flags)?;
    detail.text("name", name)?;
    detail.enumeration("kind", *kind, SpanKind::as_str_name)?;
    detail.field("start_time_unix_nano", start_time_unix_nano)?;
    detail.field("end_time_unix_nano", end_time_unix_nano)?;
    detail.attributes("attributes", attributes)?;
    detail.field("dropped_attributes_count", dropped_attributes_count)?;
    detail.items("events", events, write_event)?;
    detail.field("dropped_events_count", dropped_events_count)?;
    detail.items("links", links, write_link)?;
    detail.field("dropped_links_count", dropped_links_count)?;
    detail.optional("status", status, write_status)
}

fn write_event(detail: &mut Detail<'_>, event: &Event) -> fmt::Result {
    let Event {
        time_unix_nano,
        name,
        attributes,
        dropped_attributes_count,
    } = event;
    detail.field("time_unix_nano", time_unix_nano)?;
    detail.text("name", name)?;
    detail.attributes("attributes", attributes)?;
    detail.field("dropped_attributes_count", dropped_attributes_count)
}

fn write_link(detail: &mut Detail<'_>, link: &Link) -> fmt::Result {
    let Link {
        trace_id,
        span_id,
        trace_state,
        attributes,
        dropped_attributes_count,
        flags,
    } = link;
    detail.bytes("trace_id", trace_id)?;
    detail.bytes("span_id", span_id)?;
    detail.text("trace_state", trace_state)?;
    detail.attributes("attributes", attributes)?;
    detail.field("dropped_attributes_count", dropped_attributes_count)?;
    detail.field("flags", flags)
}

fn write_status(detail: &mut Detail<'_>, status: &Status) -> fmt::Result {
    let Status { message, code } = status;
    detail.text("message", message)?;
    detail.enumeration("code", *code, StatusCode::as_str_name)
}

fn write_resource_logs(detail: &mut Detail<'_>, resource_logs: &ResourceLogs) -> fmt::Result {
    let ResourceLogs {
        resource,
        scope_logs,
        schema_url,
    } = resource_logs;
    detail.optional("resource", resource, write_resource)?;
    detail.items("scope_logs", scope_logs, write_scope_logs)?;
    detail.text("schema_url", schema_url)
}

fn write_scope_logs(detail: &mut Detail<'_>, scope_logs: &ScopeLogs) -> fmt::Result {
    let ScopeLogs {
        scope,
        log_records,
        schema_url,
    } = scope_logs;
    detail.optional("scope", scope, write_scope)?;
    detail.items("log_records", log_records, write_log_record)?;
    detail.text("schema_url", schema_url)
}

fn write_log_record(detail: &mut Detail<'_>, record: &LogRecord) -> fmt::Result {
    let LogRecord {
        time_unix_nano,
        observed_time_unix_nano,
        severity_number,
        severity_text,
        body,
        attributes,
        dropped_attributes_count,
        flags,
        trace_id,
        span_id,
        event_name,
    } = record;
    detail.field("time_unix_nano", time_unix_nano)?;
    detail.field("observed_time_unix_nano", observed_time_unix_nano)?;
    detail.enumeration("severity_number", *severity_number, SeverityNumber::as_str_name)?;
    detail.text("severity_text", severity_text)?;
    detail.field("body", Value(body.as_ref()))?;
    detail.attributes("attributes", attributes)?;
    detail.field("dropped_attributes_count", dropped_attributes_count)?;
    detail.field("flags", flags)?;
    detail.bytes("trace_id", trace_id)?;
    detail.bytes("span_id", span_id)?;
    detail.text("event_name", event_name)
}

fn write_resource_metrics(detail: &mut Detail<'_>, resource_metrics: &ResourceMetrics) -> fmt::Result {
    let ResourceMetrics {
        resource,
        scope_metrics,
        schema_url,
    } = resource_metrics;
    detail.optional("resource", resource, write_resource)?;
    detail.items("scope_metrics", scope_metrics, write_scope_metrics)?;
    detail.text("schema_url", schema_url)
}

fn write_scope_metrics(detail: &mut Detail<'_>, scope_metrics: &ScopeMetrics) -> fmt::Result {
    let ScopeMetrics {
        scope,
        metrics,
        schema_url,
    } = scope_metrics;
    detail.optional("scope", scope, write_scope)?;
    detail.items("metrics", metrics, write_metric)?;
    detail.text("schema_url", schema_url)
}

fn write_metric(detail: &mut Detail<'_>, metric: &Metric) -> fmt::Result {
    let Metric {
        name,
        description,
        unit,
        metadata,
        data,
    } = metric;
    detail.text("name", name)?;
    detail.text("description", description)?;
    detail.text("unit", unit)?;
    detail.attributes("metadata", metadata)?;
    match data {
        None => detail.field("data", "none"),
        Some(MetricData::Gauge(Gauge { data_points })) => detail.nested("gauge", |detail| {
            detail.items("data_points", data_points, write_number_data_point)
        }),
        Some(MetricData::Sum(Sum {
            data_points,
            aggregation_temporality,
            is_monotonic,
        })) => detail.nested("sum", |detail| {
            detail.items("data_points", data_points, write_number_data_point)?;
            detail.enumeration(
                "aggregation_temporality",
                *aggregation_temporality,
                AggregationTemporality::as_str_name,
            )?;
            detail.field("is_monotonic", is_monotonic)
        }),
        Some(MetricData::Histogram(Histogram {
            data_points,
            aggregation_temporality,
        })) => detail.nested("histogram", |detail| {
            detail.items("data_points", data_points, write_histogram_data_point)?;
            detail.enumeration(
                "aggregation_temporality",
                *aggregation_temporality,
                AggregationTemporality::as_str_name,
            )
        }),
        Some(MetricData::ExponentialHistogram(ExponentialHistogram {
            data_points,
            aggregation_temporality,
        })) => detail.nested("exponential_histogram", |detail| {
            detail.items("data_points", data_points, write_exponential_histogram_data_point)?;
            detail.enumeration(
                "aggregation_temporality",
                *aggregation_temporality,
                AggregationTemporality::as_str_name,
            )
        }),
        Some(MetricData::Summary(Summary { data_points })) => detail.nested("summary", |detail| {
            detail.items("data_points", data_points, write_summary_data_point)
        }),
    }
}

fn write_number_data_point(detail: &mut Detail<'_>, point: &NumberDataPoint) -> fmt::Result {
    let NumberDataPoint {
        attributes,
        start_time_unix_nano,
        time_unix_nano,
        exemplars,
        flags,
        value,
    } = point;
    detail.attributes("attributes", attributes)?;
    detail.field("start_time_unix_nano", start_time_unix_nano)?;
    detail.field("time_unix_nano", time_unix_nano)?;
    match value {
        None => detail.field("value", "none")?,
        Some(NumberValue::AsDouble(value)) => detail.field("as_double", format_args!("{value:?}"))?,
        Some(NumberValue::AsInt(value)) => detail.field("as_int", value)?,
    }
    detail.items("exemplars", exemplars, write_exemplar)?;
    detail.field("flags", flags)
}

fn write_histogram_data_point(detail: &mut Detail<'_>, point: &HistogramDataPoint) -> fmt::Result {
    let HistogramDataPoint {
        attributes,
        start_time_unix_nano,
        time_unix_nano,
        count,
        sum,
        bucket_counts,
        explicit_bounds,
        exemplars,
        flags,
        min,
        max,
    } = point;
    detail.attributes("attributes", attributes)?;
    detail.field("start_time_unix_nano", start_time_unix_nano)?;
    detail.field("time_unix_nano", time_unix_nano)?;
    detail.field("count", count)?;
    detail.field("sum", Maybe(*sum))?;
    detail.field("bucket_counts", format_args!("{bucket_counts:?}"))?;
    detail.field("explicit_bounds", format_args!("{explicit_bounds:?}"))?;
    detail.items("exemplars", exemplars, write_exemplar)?;
    detail.field("flags", flags)?;
    detail.field("min", Maybe(*min))?;
    detail.field("max", Maybe(*max))
}

fn write_exponential_histogram_data_point(
    detail: &mut Detail<'_>, point: &ExponentialHistogramDataPoint,
) -> fmt::Result {
    let ExponentialHistogramDataPoint {
        attributes,
        start_time_unix_nano,
        time_unix_nano,
        count,
        sum,
        scale,
        zero_count,
        positive,
        negative,
        flags,
        exemplars,
        min,
        max,
        zero_threshold,
    } = point;
    detail.attributes("attributes", attributes)?;
    detail.field("start_time_unix_nano", start_time_unix_nano)?;
    detail.field("time_unix_nano", time_unix_nano)?;
    detail.field("count", count)?;
    detail.field("sum", Maybe(*sum))?;
    detail.field("scale", scale)?;
    detail.field("zero_count", zero_count)?;
    detail.optional("positive", positive, write_buckets)?;
    detail.optional("negative", negative, write_buckets)?;
    detail.field("flags", flags)?;
    detail.items("exemplars", exemplars, write_exemplar)?;
    detail.field("min", Maybe(*min))?;
    detail.field("max", Maybe(*max))?;
    detail.field("zero_threshold", format_args!("{zero_threshold:?}"))
}

fn write_buckets(detail: &mut Detail<'_>, buckets: &Buckets) -> fmt::Result {
    let Buckets { offset, bucket_counts } = buckets;
    detail.field("offset", offset)?;
    detail.field("bucket_counts", format_args!("{bucket_counts:?}"))
}

fn write_summary_data_point(detail: &mut Detail<'_>, point: &SummaryDataPoint) -> fmt::Result {
    let SummaryDataPoint {
        attributes,
        start_time_unix_nano,
        time_unix_nano,
        count,
        sum,
        quantile_values,
        flags,
    } = point;
    detail.attributes("attributes", attributes)?;
    detail.field("start_time_unix_nano", start_time_unix_nano)?;
    detail.field("time_unix_nano", time_unix_nano)?;
    detail.field("count", count)?;
    detail.field("sum", format_args!("{sum:?}"))?;
    detail.items("quantile_values", quantile_values, write_value_at_quantile)?;
    detail.field("flags", flags)
}

fn write_value_at_quantile(detail: &mut Detail<'_>, point: &ValueAtQuantile) -> fmt::Result {
    let ValueAtQuantile { quantile, value } = point;
    detail.field("quantile", format_args!("{quantile:?}"))?;
    detail.field("value", format_args!("{value:?}"))
}

fn write_exemplar(detail: &mut Detail<'_>, exemplar: &Exemplar) -> fmt::Result {
    let Exemplar {
        filtered_attributes,
        time_unix_nano,
        span_id,
        trace_id,
        value,
    } = exemplar;
    detail.attributes("filtered_attributes", filtered_attributes)?;
    detail.field("time_unix_nano", time_unix_nano)?;
    detail.bytes("span_id", span_id)?;
    detail.bytes("trace_id", trace_id)?;
    match value {
        None => detail.field("value", "none"),
        Some(ExemplarValue::AsDouble(value)) => detail.field("as_double", format_args!("{value:?}")),
        Some(ExemplarValue::AsInt(value)) => detail.field("as_int", value),
    }
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::metrics::v1::{Gauge, Sum};

    use super::*;

    /// Writes a request with `write` and returns the text.
    fn rendered<T>(request: &T, write: fn(&mut String, &T) -> fmt::Result) -> String {
        let mut output = String::new();
        write(&mut output, request).unwrap();
        output
    }

    /// Asserts that each expected line is a whole line of `output`, ignoring indentation.
    fn assert_has_lines(output: &str, expected: &[impl AsRef<str>]) {
        let lines: Vec<&str> = output.lines().map(str::trim).collect();
        let missing: Vec<&str> = expected
            .iter()
            .map(AsRef::as_ref)
            .filter(|line| !lines.contains(line))
            .collect();
        assert!(missing.is_empty(), "missing lines {missing:#?} in:\n{output}");
    }

    fn kv(key: &str, value: AnyValueKind) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    fn string_value(text: &str) -> AnyValueKind {
        AnyValueKind::StringValue(text.to_string())
    }

    // Each message below sets every field, with a value no other field uses, and with no `..Default::default()`. A
    // field added to the protos fails to compile here, and a field the writers skip fails the line checks.

    fn resource() -> Resource {
        Resource {
            attributes: vec![kv("res.key", string_value("res-value"))],
            dropped_attributes_count: 11,
            entity_refs: vec![EntityRef {
                schema_url: "entity-schema".to_string(),
                r#type: "entity-type".to_string(),
                id_keys: vec!["id-a".to_string(), "id-b".to_string()],
                description_keys: vec!["desc-a".to_string()],
            }],
        }
    }

    fn scope() -> InstrumentationScope {
        InstrumentationScope {
            name: "scope-name".to_string(),
            version: "1.2.3".to_string(),
            attributes: vec![kv("scope.key", AnyValueKind::IntValue(7))],
            dropped_attributes_count: 12,
        }
    }

    /// The lines that `resource()` and `scope()` write, and the schema URLs that sit beside them.
    const RESOURCE_AND_SCOPE_LINES: &[&str] = &[
        "res.key=\"res-value\"",
        "dropped_attributes_count: 11",
        "schema_url: \"entity-schema\"",
        "type: \"entity-type\"",
        "id_keys: [\"id-a\", \"id-b\"]",
        "description_keys: [\"desc-a\"]",
        "name: \"scope-name\"",
        "version: \"1.2.3\"",
        "scope.key=7",
        "dropped_attributes_count: 12",
        "schema_url: \"resource-schema\"",
        "schema_url: \"scope-schema\"",
    ];

    fn traces_request(spans: Vec<Span>) -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(resource()),
                scope_spans: vec![ScopeSpans {
                    scope: Some(scope()),
                    spans,
                    schema_url: "scope-schema".to_string(),
                }],
                schema_url: "resource-schema".to_string(),
            }],
        }
    }

    fn logs_request(log_records: Vec<LogRecord>) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(resource()),
                scope_logs: vec![ScopeLogs {
                    scope: Some(scope()),
                    log_records,
                    schema_url: "scope-schema".to_string(),
                }],
                schema_url: "resource-schema".to_string(),
            }],
        }
    }

    fn metrics_request(metrics: Vec<Metric>) -> ExportMetricsServiceRequest {
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(resource()),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(scope()),
                    metrics,
                    schema_url: "scope-schema".to_string(),
                }],
                schema_url: "resource-schema".to_string(),
            }],
        }
    }

    #[test]
    fn resource_and_scope_are_written_for_every_signal() {
        let outputs = [
            rendered(&traces_request(vec![]), write_traces),
            rendered(&logs_request(vec![]), write_logs),
            rendered(&metrics_request(vec![]), write_metrics),
        ];

        for output in outputs {
            assert_has_lines(&output, RESOURCE_AND_SCOPE_LINES);
        }
    }

    #[test]
    fn traces_write_every_field() {
        let span = Span {
            trace_id: vec![0x01; 16],
            span_id: vec![0x02; 8],
            trace_state: "ts=1".to_string(),
            parent_span_id: vec![0x03; 8],
            flags: 301,
            name: "span-name".to_string(),
            kind: 2,
            start_time_unix_nano: 1_700_000_000_000_000_001,
            end_time_unix_nano: 1_700_000_000_000_000_002,
            attributes: vec![kv("span.key", AnyValueKind::BoolValue(true))],
            dropped_attributes_count: 21,
            events: vec![Event {
                time_unix_nano: 4001,
                name: "event-name".to_string(),
                attributes: vec![kv("event.key", AnyValueKind::DoubleValue(1.5))],
                dropped_attributes_count: 22,
            }],
            dropped_events_count: 23,
            links: vec![Link {
                trace_id: vec![0x04; 16],
                span_id: vec![0x05; 8],
                trace_state: "link-ts".to_string(),
                attributes: vec![kv("link.key", AnyValueKind::BytesValue(vec![0xab; 3]))],
                dropped_attributes_count: 24,
                flags: 302,
            }],
            dropped_links_count: 25,
            status: Some(Status {
                message: "boom".to_string(),
                code: 2,
            }),
        };
        let output = rendered(&traces_request(vec![span]), write_traces);
        assert_has_lines(
            &output,
            &[
                "trace_id: 01010101010101010101010101010101",
                "span_id: 0202020202020202",
                "trace_state: \"ts=1\"",
                "parent_span_id: 0303030303030303",
                "flags: 301",
                "name: \"span-name\"",
                "kind: SPAN_KIND_SERVER",
                "start_time_unix_nano: 1700000000000000001",
                "end_time_unix_nano: 1700000000000000002",
                "span.key=true",
                "dropped_attributes_count: 21",
                "time_unix_nano: 4001",
                "name: \"event-name\"",
                "event.key=1.5",
                "dropped_attributes_count: 22",
                "dropped_events_count: 23",
                "trace_id: 04040404040404040404040404040404",
                "span_id: 0505050505050505",
                "trace_state: \"link-ts\"",
                "link.key=ababab",
                "dropped_attributes_count: 24",
                "flags: 302",
                "dropped_links_count: 25",
                "message: \"boom\"",
                "code: STATUS_CODE_ERROR",
            ],
        );
    }

    #[test]
    fn logs_write_every_field() {
        let record = LogRecord {
            time_unix_nano: 5001,
            observed_time_unix_nano: 5002,
            severity_number: 17,
            severity_text: "ERROR".to_string(),
            body: Some(AnyValue {
                value: Some(string_value("log-body")),
            }),
            attributes: vec![kv("log.key", AnyValueKind::IntValue(9))],
            dropped_attributes_count: 31,
            flags: 303,
            trace_id: vec![0x06; 16],
            span_id: vec![0x07; 8],
            event_name: "event.name".to_string(),
        };
        let output = rendered(&logs_request(vec![record]), write_logs);
        assert_has_lines(
            &output,
            &[
                "time_unix_nano: 5001",
                "observed_time_unix_nano: 5002",
                "severity_number: SEVERITY_NUMBER_ERROR",
                "severity_text: \"ERROR\"",
                "body: \"log-body\"",
                "log.key=9",
                "dropped_attributes_count: 31",
                "flags: 303",
                "trace_id: 06060606060606060606060606060606",
                "span_id: 0707070707070707",
                "event_name: \"event.name\"",
            ],
        );
    }

    /// An exemplar whose every value follows from `n`, so that each data point can be told apart.
    fn exemplar(n: u8) -> Exemplar {
        Exemplar {
            filtered_attributes: vec![kv(&format!("ex{n}.key"), AnyValueKind::IntValue(i64::from(n)))],
            time_unix_nano: 7000 + u64::from(n),
            span_id: vec![n; 8],
            trace_id: vec![n; 16],
            value: Some(ExemplarValue::AsInt(700 + i64::from(n))),
        }
    }

    fn exemplar_lines(n: u8) -> Vec<String> {
        let (span_id, trace_id) = (format!("{n:02x}").repeat(8), format!("{n:02x}").repeat(16));
        vec![
            format!("ex{n}.key={n}"),
            format!("time_unix_nano: {}", 7000 + u64::from(n)),
            format!("span_id: {span_id}"),
            format!("trace_id: {trace_id}"),
            format!("as_int: {}", 700 + i64::from(n)),
        ]
    }

    fn metric(name: &str, data: Option<MetricData>) -> Metric {
        Metric {
            name: name.to_string(),
            description: format!("{name} description"),
            unit: format!("{name}-unit"),
            metadata: vec![kv(&format!("{name}.meta"), string_value("meta-value"))],
            data,
        }
    }

    #[test]
    fn metrics_write_every_field_of_every_type() {
        let gauge = metric(
            "gauge",
            Some(MetricData::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    attributes: vec![kv("gauge.point", AnyValueKind::IntValue(1))],
                    start_time_unix_nano: 6001,
                    time_unix_nano: 6002,
                    exemplars: vec![exemplar(1)],
                    flags: 6003,
                    value: Some(NumberValue::AsDouble(2.5)),
                }],
            })),
        );
        let sum = metric(
            "sum",
            Some(MetricData::Sum(Sum {
                data_points: vec![NumberDataPoint {
                    attributes: vec![kv("sum.point", AnyValueKind::IntValue(2))],
                    start_time_unix_nano: 6011,
                    time_unix_nano: 6012,
                    exemplars: vec![exemplar(2)],
                    flags: 6013,
                    value: Some(NumberValue::AsInt(-3)),
                }],
                aggregation_temporality: 2,
                is_monotonic: true,
            })),
        );
        let histogram = metric(
            "histogram",
            Some(MetricData::Histogram(Histogram {
                data_points: vec![HistogramDataPoint {
                    attributes: vec![kv("histogram.point", AnyValueKind::IntValue(3))],
                    start_time_unix_nano: 8001,
                    time_unix_nano: 8002,
                    count: 8003,
                    sum: Some(12.5),
                    bucket_counts: vec![1, 2, 3],
                    explicit_bounds: vec![0.5, 1.5],
                    exemplars: vec![exemplar(3)],
                    flags: 8004,
                    min: Some(0.25),
                    max: Some(9.75),
                }],
                aggregation_temporality: 1,
            })),
        );
        let exponential_histogram = metric(
            "exponential",
            Some(MetricData::ExponentialHistogram(ExponentialHistogram {
                data_points: vec![ExponentialHistogramDataPoint {
                    attributes: vec![kv("exponential.point", AnyValueKind::IntValue(4))],
                    start_time_unix_nano: 9001,
                    time_unix_nano: 9002,
                    count: 9003,
                    sum: Some(3.5),
                    scale: -2,
                    zero_count: 9004,
                    positive: Some(Buckets {
                        offset: 3,
                        bucket_counts: vec![4, 5],
                    }),
                    negative: Some(Buckets {
                        offset: -4,
                        bucket_counts: vec![6],
                    }),
                    flags: 9005,
                    exemplars: vec![exemplar(4)],
                    min: Some(0.125),
                    max: Some(8.875),
                    zero_threshold: 0.0625,
                }],
                aggregation_temporality: 1,
            })),
        );
        let summary = metric(
            "summary",
            Some(MetricData::Summary(Summary {
                data_points: vec![SummaryDataPoint {
                    attributes: vec![kv("summary.point", AnyValueKind::IntValue(5))],
                    start_time_unix_nano: 10_001,
                    time_unix_nano: 10_002,
                    count: 10_003,
                    sum: 99.5,
                    quantile_values: vec![ValueAtQuantile {
                        quantile: 0.99,
                        value: 7.25,
                    }],
                    flags: 10_004,
                }],
            })),
        );
        let metrics = vec![
            gauge,
            sum,
            histogram,
            exponential_histogram,
            summary,
            metric("empty", None),
        ];
        let output = rendered(&metrics_request(metrics), write_metrics);

        for n in 1..=4 {
            assert_has_lines(&output, &exemplar_lines(n));
        }
        assert_has_lines(
            &output,
            &[
                // Every metric.
                "name: \"gauge\"",
                "description: \"gauge description\"",
                "unit: \"gauge-unit\"",
                "gauge.meta=\"meta-value\"",
                "name: \"empty\"",
                "data: none",
                // Gauge and sum.
                "gauge:",
                "gauge.point=1",
                "start_time_unix_nano: 6001",
                "time_unix_nano: 6002",
                "flags: 6003",
                "as_double: 2.5",
                "sum:",
                "sum.point=2",
                "flags: 6013",
                "as_int: -3",
                "aggregation_temporality: AGGREGATION_TEMPORALITY_CUMULATIVE",
                "is_monotonic: true",
                // Histogram.
                "histogram:",
                "histogram.point=3",
                "start_time_unix_nano: 8001",
                "count: 8003",
                "sum: 12.5",
                "bucket_counts: [1, 2, 3]",
                "explicit_bounds: [0.5, 1.5]",
                "flags: 8004",
                "min: 0.25",
                "max: 9.75",
                "aggregation_temporality: AGGREGATION_TEMPORALITY_DELTA",
                // Exponential histogram.
                "exponential_histogram:",
                "exponential.point=4",
                "count: 9003",
                "sum: 3.5",
                "scale: -2",
                "zero_count: 9004",
                "offset: 3",
                "bucket_counts: [4, 5]",
                "offset: -4",
                "bucket_counts: [6]",
                "flags: 9005",
                "min: 0.125",
                "max: 8.875",
                "zero_threshold: 0.0625",
                // Summary.
                "summary:",
                "summary.point=5",
                "count: 10003",
                "sum: 99.5",
                "quantile: 0.99",
                "value: 7.25",
                "flags: 10004",
            ],
        );
    }

    #[test]
    fn an_absent_optional_field_is_written_as_none() {
        let mut output = String::new();
        let mut detail = Detail::new(&mut output);
        write_resource_metrics(&mut detail, &ResourceMetrics::default()).unwrap();
        write_histogram_data_point(&mut detail, &HistogramDataPoint::default()).unwrap();

        assert_has_lines(
            &output,
            &[
                "resource: none",
                "scope_metrics: []",
                "schema_url: \"\"",
                "sum: none",
                "min: none",
                "max: none",
            ],
        );
    }

    #[test]
    fn enumerations_are_written_as_proto_names_or_as_the_unknown_number() {
        let cases = [
            (3, "kind: SPAN_KIND_CLIENT"),
            (0, "kind: SPAN_KIND_UNSPECIFIED"),
            (99, "kind: 99"),
            (-1, "kind: -1"),
        ];

        for (kind, expected) in cases {
            let span = Span {
                kind,
                ..Default::default()
            };
            let mut output = String::new();
            write_span(&mut Detail::new(&mut output), &span).unwrap();

            assert_has_lines(&output, &[expected]);
        }
    }

    #[test]
    fn values_are_written_on_one_line() {
        let any = |kind| Some(AnyValue { value: Some(kind) });
        let array = |values| AnyValueKind::ArrayValue(ArrayValue { values });
        let long_hex = "ab".repeat(MAX_HEX_BYTES);
        let cases = [
            (None, "none"),
            (Some(AnyValue { value: None }), "none"),
            (any(string_value("1")), "\"1\""),
            (any(string_value("")), "\"\""),
            (any(string_value("a\nb")), "\"a\\nb\""),
            // A quote, a backslash or a line separator in a string can't be mistaken for the syntax around it.
            (any(string_value("a\"b")), "\"a\\\"b\""),
            (any(string_value("a\\nb")), "\"a\\\\nb\""),
            (any(string_value("a\u{2028}b")), "\"a\\u{2028}b\""),
            (any(string_value("a\", \"b")), "\"a\\\", \\\"b\""),
            (
                any(array(vec![
                    AnyValue {
                        value: Some(string_value("a")),
                    },
                    AnyValue {
                        value: Some(string_value("b")),
                    },
                ])),
                "[\"a\", \"b\"]",
            ),
            (any(AnyValueKind::BoolValue(false)), "false"),
            (any(AnyValueKind::IntValue(-5)), "-5"),
            (any(AnyValueKind::DoubleValue(1.0)), "1.0"),
            (any(AnyValueKind::BytesValue(vec![0x0f, 0xa0])), "0fa0"),
            (any(AnyValueKind::BytesValue(vec![])), "<0 bytes>"),
            (
                any(AnyValueKind::BytesValue(vec![0xab; MAX_HEX_BYTES])),
                long_hex.as_str(),
            ),
            (
                any(AnyValueKind::BytesValue(vec![0xab; MAX_HEX_BYTES + 1])),
                "<65 bytes>",
            ),
            (
                any(AnyValueKind::BytesValue(vec![0xab; 10_000_000])),
                "<10000000 bytes>",
            ),
            (
                any(array(vec![
                    AnyValue {
                        value: Some(AnyValueKind::IntValue(1)),
                    },
                    AnyValue {
                        value: Some(string_value("two")),
                    },
                ])),
                "[1, \"two\"]",
            ),
            (
                any(AnyValueKind::KvlistValue(KeyValueList {
                    values: vec![
                        kv("a", AnyValueKind::BytesValue(vec![1])),
                        kv(
                            "b",
                            array(vec![AnyValue {
                                value: Some(AnyValueKind::BoolValue(true)),
                            }]),
                        ),
                    ],
                })),
                "{a=01, b=[true]}",
            ),
            // A key that holds the separators is quoted, so it can't pass for several pairs.
            (
                any(AnyValueKind::KvlistValue(KeyValueList {
                    values: vec![kv("a=1, b", AnyValueKind::IntValue(2))],
                })),
                "{\"a=1, b\"=2}",
            ),
            (
                any(AnyValueKind::KvlistValue(KeyValueList {
                    values: vec![kv("a", AnyValueKind::IntValue(1)), kv("b", AnyValueKind::IntValue(2))],
                })),
                "{a=1, b=2}",
            ),
        ];

        for (value, expected) in cases {
            assert_eq!(Value(value.as_ref()).to_string(), expected);
        }
    }

    #[test]
    fn a_sender_cannot_start_a_new_line_in_the_output() {
        let span = Span {
            name: "a\nspans[9]:".to_string(),
            attributes: vec![kv("k\nz", string_value("v"))],
            ..Default::default()
        };
        let mut output = String::new();
        write_span(&mut Detail::new(&mut output), &span).unwrap();

        assert_has_lines(&output, &["name: \"a\\nspans[9]:\"", "\"k\\nz\"=\"v\""]);
    }

    #[test]
    fn a_key_is_quoted_only_when_it_holds_syntax_or_unprintable_characters() {
        let cases = [
            ("http.request-method_1", "http.request-method_1=1"),
            ("ünï", "ünï=1"),
            ("", "\"\"=1"),
            ("a=b", "\"a=b\"=1"),
            ("a,b", "\"a,b\"=1"),
            ("a b", "\"a b\"=1"),
            ("a{b", "\"a{b\"=1"),
            ("a}b", "\"a}b\"=1"),
            ("a[b", "\"a[b\"=1"),
            ("a]b", "\"a]b\"=1"),
            ("a\"b", "\"a\\\"b\"=1"),
            ("a\\b", "\"a\\\\b\"=1"),
            ("a\tb", "\"a\\tb\"=1"),
            ("a\u{2028}b", "\"a\\u{2028}b\"=1"),
        ];

        for (key, expected) in cases {
            let attribute = kv(key, AnyValueKind::IntValue(1));
            assert_eq!(Pair(&attribute).to_string(), expected, "key {key:?}");
        }
    }

    #[test]
    fn every_item_of_a_large_request_is_written() {
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: None,
                scope_logs: vec![ScopeLogs {
                    scope: None,
                    log_records: vec![LogRecord::default(); 10_000],
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };

        let output = rendered(&request, write_logs);

        assert_eq!(output.matches("log_records[").count(), 10_000);
        assert!(output.contains("log_records[9999]:"));
    }
}
