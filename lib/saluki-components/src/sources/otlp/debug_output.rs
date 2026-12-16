//! Debug logging of the OTLP data the source receives.
//!
//! Operators turn this on to confirm that data is arriving and to see what it looks like. It's a view into what was
//! received and doesn't change what the source processes or sends.
//!
//! The summary is a separate event, so an oversized body doesn't prevent the summary from reaching syslog.
//! The body is written straight into one buffer, field by field, without building or joining individual lines.

use std::borrow::Cow;
use std::fmt::{self, Display, Write as _};

use otlp_protos::opentelemetry::proto::collector::logs::v1::ExportLogsServiceRequest;
use otlp_protos::opentelemetry::proto::collector::metrics::v1::ExportMetricsServiceRequest;
use otlp_protos::opentelemetry::proto::collector::trace::v1::ExportTraceServiceRequest;
use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value as AnyValueKind, AnyValue, KeyValue};
use otlp_protos::opentelemetry::proto::metrics::v1::{metric::Data as MetricData, Metric};
use tracing::{enabled, info, Level};

use super::logs::transform::derive_status;
use crate::common::otlp::traces::transform::bytes_to_hex_lowercase;
use crate::common::otlp::value::otlp_value_to_string;

/// How much detail is logged for each received OTLP export request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OtlpDebugVerbosity {
    /// Log nothing.
    #[default]
    None,

    /// Log one summary line per request, with the number of items received.
    Basic,

    /// Log the summary line, then about one line for each item received.
    Normal,

    /// Log the summary line, then every field of every item received.
    Detailed,
}

/// Logs the OTLP data the source receives, at the configured verbosity.
#[derive(Clone, Copy, Debug, Default)]
pub struct OtlpDebugOutput {
    verbosity: OtlpDebugVerbosity,
}

impl OtlpDebugOutput {
    /// Creates debug output that logs at `verbosity`.
    pub fn new(verbosity: OtlpDebugVerbosity) -> Self {
        Self { verbosity }
    }

    /// Logs a received metrics export request.
    pub fn log_metrics(&self, request: &ExportMetricsServiceRequest) {
        self.log_request(
            || summarize_metrics(request),
            |output| write_normal_metrics(output, request),
            |output| write_detailed(output, request),
        )
    }

    /// Logs a received logs export request.
    pub fn log_logs(&self, request: &ExportLogsServiceRequest) {
        self.log_request(
            || summarize_logs(request),
            |output| write_normal_logs(output, request),
            |output| write_detailed(output, request),
        )
    }

    /// Logs a received traces export request.
    pub fn log_traces(&self, request: &ExportTraceServiceRequest) {
        self.log_request(
            || summarize_traces(request),
            |output| write_normal_traces(output, request),
            |output| write_detailed(output, request),
        )
    }

    /// Logs the summary before rendering the optional body.
    fn log_request(
        &self, summary: impl FnOnce() -> String, normal_body: impl FnOnce(&mut String) -> fmt::Result,
        detailed_body: impl FnOnce(&mut String) -> fmt::Result,
    ) {
        if self.verbosity == OtlpDebugVerbosity::None || !enabled!(Level::INFO) {
            return;
        }

        info!("{}", summary());

        let mut body = String::new();
        // Writing to a `String` can't fail, so the results carry nothing.
        let _ = match self.verbosity {
            OtlpDebugVerbosity::Normal => normal_body(&mut body),
            OtlpDebugVerbosity::Detailed => detailed_body(&mut body),
            OtlpDebugVerbosity::None | OtlpDebugVerbosity::Basic => return,
        };

        // Skip the leading separator without changing the line breaks between items.
        let message = body.strip_prefix('\n').unwrap_or(&body);
        if !message.is_empty() {
            info!("{message}");
        }
    }
}

/// Summarizes a metrics export request: how many resources, metrics and data points it carries.
fn summarize_metrics(request: &ExportMetricsServiceRequest) -> String {
    let metrics = request
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics)
        .flat_map(|scope| &scope.metrics);
    let (metric_count, data_point_count) = metrics.fold((0, 0), |(metrics, points), metric| {
        (metrics + 1, points + count_data_points(metric))
    });

    format!(
        "Metrics: resource metrics: {}, metrics: {metric_count}, data points: {data_point_count}",
        request.resource_metrics.len()
    )
}

/// Summarizes a logs export request: how many resources and log records it carries.
fn summarize_logs(request: &ExportLogsServiceRequest) -> String {
    let log_record_count: usize = request
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .map(|scope| scope.log_records.len())
        .sum();

    format!(
        "Logs: resource logs: {}, log records: {log_record_count}",
        request.resource_logs.len()
    )
}

/// Summarizes a traces export request: how many resources and spans it carries.
fn summarize_traces(request: &ExportTraceServiceRequest) -> String {
    let span_count: usize = request
        .resource_spans
        .iter()
        .flat_map(|resource| &resource.scope_spans)
        .map(|scope| scope.spans.len())
        .sum();

    format!(
        "Traces: resource spans: {}, spans: {span_count}",
        request.resource_spans.len()
    )
}

/// Writes one line per metric: its name, type, unit and number of data points.
fn write_normal_metrics(output: &mut String, request: &ExportMetricsServiceRequest) -> fmt::Result {
    let metrics = request
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics)
        .flat_map(|scope| &scope.metrics);

    for metric in metrics {
        write!(output, "\n{} ({}", Escaped(&metric.name), metric_kind(metric))?;
        if !metric.unit.is_empty() {
            write!(output, ", unit: {}", Escaped(&metric.unit))?;
        }
        write!(output, ") data points: {}", count_data_points(metric))?;
    }
    Ok(())
}

/// Writes one line per log record: its severity, body and attributes.
fn write_normal_logs(output: &mut String, request: &ExportLogsServiceRequest) -> fmt::Result {
    let records = request
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .flat_map(|scope| &scope.log_records);

    for record in records {
        // Falls back from the severity text to the name of the severity number's range, as the logs pipeline does.
        let status = derive_status(None, &record.severity_text, record.severity_number);
        let severity = if status.is_empty() { "UNSPECIFIED" } else { &*status };

        let mut line = ItemLine::start(output)?;
        line.text(severity)?;
        line.text(&value_text(record.body.as_ref()))?;
        line.attributes(&record.attributes)?;
    }
    Ok(())
}

/// Writes one line per span: its name, trace and span IDs, and attributes.
fn write_normal_traces(output: &mut String, request: &ExportTraceServiceRequest) -> fmt::Result {
    let spans = request
        .resource_spans
        .iter()
        .flat_map(|resource| &resource.scope_spans)
        .flat_map(|scope| &scope.spans);

    for span in spans {
        let mut line = ItemLine::start(output)?;
        line.text(&span.name)?;
        line.hex(&span.trace_id)?;
        line.hex(&span.span_id)?;
        line.attributes(&span.attributes)?;
    }
    Ok(())
}

/// Writes every field of a received request, through its `Debug` implementation.
///
/// Byte fields such as trace and span IDs print as lists of numbers rather than hex.
fn write_detailed(output: &mut String, request: &impl fmt::Debug) -> fmt::Result {
    write!(output, "\n{request:#?}")
}

/// One line of `normal` output, written field by field.
///
/// Fields are separated by single spaces, and empty fields are left out. Every field is escaped as it's written, so a
/// sender can't split a line into several, and nothing is built up in memory before it reaches the output.
struct ItemLine<'a> {
    output: &'a mut String,
    has_fields: bool,
}

impl<'a> ItemLine<'a> {
    /// Starts a new line.
    fn start(output: &'a mut String) -> Result<Self, fmt::Error> {
        output.write_char('\n')?;
        Ok(Self {
            output,
            has_fields: false,
        })
    }

    /// Writes the space that separates a field from the one before it.
    fn separate(&mut self) -> fmt::Result {
        if self.has_fields {
            self.output.write_char(' ')?;
        }
        self.has_fields = true;
        Ok(())
    }

    /// Writes a text field, unless it's empty.
    fn text(&mut self, text: &str) -> fmt::Result {
        if text.is_empty() {
            return Ok(());
        }
        self.separate()?;
        write!(self.output, "{}", Escaped(text))
    }

    /// Writes a byte field as lowercase hex, unless it's empty.
    fn hex(&mut self, bytes: &[u8]) -> fmt::Result {
        self.text(&bytes_to_hex_lowercase(bytes))
    }

    /// Writes each attribute as a `key=value` field.
    fn attributes(&mut self, attributes: &[KeyValue]) -> fmt::Result {
        for attribute in attributes {
            self.separate()?;
            write!(
                self.output,
                "{}={}",
                Escaped(&attribute.key),
                Escaped(&value_text(attribute.value.as_ref()))
            )?;
        }
        Ok(())
    }
}

/// Returns the text of an attribute or body value. An absent value is empty. A string value isn't copied.
fn value_text(value: Option<&AnyValue>) -> Cow<'_, str> {
    match value.and_then(|value| value.value.as_ref()) {
        Some(AnyValueKind::StringValue(text)) => Cow::Borrowed(text),
        Some(other) => Cow::Owned(otlp_value_to_string(other).unwrap_or_default()),
        None => Cow::Borrowed(""),
    }
}

/// Text with its control characters escaped, so a line of `normal` output can't be split into several by the data it
/// describes.
///
/// A sender controls the names and values that end up in a line. A newline in one would otherwise start what looks
/// like a separate log entry. The text is escaped as it's written, so nothing is copied to escape it.
struct Escaped<'a>(&'a str);

impl Display for Escaped<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // U+2028 and U+2029 aren't control characters, but some log viewers break lines on them.
        let needs_escape = |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}');

        let mut clean_start = 0;
        for (index, c) in self.0.char_indices() {
            if needs_escape(c) {
                formatter.write_str(&self.0[clean_start..index])?;
                write!(formatter, "{}", c.escape_default())?;
                clean_start = index + c.len_utf8();
            }
        }
        formatter.write_str(&self.0[clean_start..])
    }
}

/// Names the type of a metric.
fn metric_kind(metric: &Metric) -> &'static str {
    match &metric.data {
        Some(MetricData::Gauge(_)) => "gauge",
        Some(MetricData::Sum(_)) => "sum",
        Some(MetricData::Histogram(_)) => "histogram",
        Some(MetricData::ExponentialHistogram(_)) => "exponential histogram",
        Some(MetricData::Summary(_)) => "summary",
        None => "empty",
    }
}

/// Counts the data points of a metric, whatever its type.
fn count_data_points(metric: &Metric) -> usize {
    match &metric.data {
        Some(MetricData::Gauge(gauge)) => gauge.data_points.len(),
        Some(MetricData::Sum(sum)) => sum.data_points.len(),
        Some(MetricData::Histogram(histogram)) => histogram.data_points.len(),
        Some(MetricData::ExponentialHistogram(histogram)) => histogram.data_points.len(),
        Some(MetricData::Summary(summary)) => summary.data_points.len(),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use otlp_protos::opentelemetry::proto::metrics::v1::{Gauge, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum};
    use otlp_protos::opentelemetry::proto::trace::v1::{ResourceSpans, ScopeSpans, Span};
    use tracing::{field::Field, subscriber::with_default, Event, Subscriber};
    use tracing_subscriber::filter::LevelFilter;
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

    use super::*;

    #[derive(Clone, Default)]
    struct CapturedMessages(Arc<Mutex<Vec<String>>>);

    impl<S: Subscriber> Layer<S> for CapturedMessages {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            assert_eq!(*event.metadata().level(), Level::INFO);
            let mut message = String::new();
            event.record(&mut |field: &Field, value: &dyn fmt::Debug| {
                if field.name() == "message" {
                    message = format!("{value:?}");
                }
            });
            self.0.lock().unwrap().push(message);
        }
    }

    fn capture(level: LevelFilter, log: impl FnOnce()) -> Vec<String> {
        let messages = CapturedMessages::default();
        let subscriber = tracing_subscriber::registry().with(level).with(messages.clone());
        with_default(subscriber, log);
        let mut messages = messages.0.lock().unwrap();
        std::mem::take(&mut *messages)
    }

    /// Builds a traces request with one resource for each entry, carrying that many spans.
    fn traces_request(spans_per_resource: &[usize]) -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: spans_per_resource
                .iter()
                .map(|&count| ResourceSpans {
                    scope_spans: vec![ScopeSpans {
                        spans: vec![Span::default(); count],
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
        }
    }

    /// Builds a logs request with one resource for each entry, carrying that many log records.
    fn logs_request(records_per_resource: &[usize]) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest {
            resource_logs: records_per_resource
                .iter()
                .map(|&count| ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records: vec![LogRecord::default(); count],
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
        }
    }

    fn metrics_request() -> ExportMetricsServiceRequest {
        let gauge = Metric {
            name: "cpu.usage".to_string(),
            unit: "1".to_string(),
            data: Some(MetricData::Gauge(Gauge {
                data_points: vec![NumberDataPoint::default(); 2],
            })),
            ..Default::default()
        };
        let sum = Metric {
            name: "requests".to_string(),
            data: Some(MetricData::Sum(Sum {
                data_points: vec![NumberDataPoint::default(); 3],
                ..Default::default()
            })),
            ..Default::default()
        };
        let empty = Metric {
            name: "pending".to_string(),
            ..Default::default()
        };

        ExportMetricsServiceRequest {
            resource_metrics: vec![
                ResourceMetrics {
                    scope_metrics: vec![ScopeMetrics {
                        metrics: vec![gauge, sum],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ResourceMetrics {
                    scope_metrics: vec![ScopeMetrics {
                        metrics: vec![empty],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            ],
        }
    }

    #[test]
    fn nothing_is_logged_when_off_or_hidden_by_the_log_level() {
        for (level, verbosity) in [
            (LevelFilter::INFO, OtlpDebugVerbosity::None),
            (LevelFilter::WARN, OtlpDebugVerbosity::Detailed),
        ] {
            let output = OtlpDebugOutput::new(verbosity);
            let events = capture(level, || {
                output.log_metrics(&metrics_request());
                output.log_logs(&logs_request(&[1]));
                output.log_traces(&traces_request(&[1]));
            });
            assert!(events.is_empty());
        }
    }

    #[test]
    fn basic_logs_one_count_summary_per_request() {
        let output = OtlpDebugOutput::new(OtlpDebugVerbosity::Basic);
        let events = capture(LevelFilter::INFO, || {
            output.log_traces(&traces_request(&[2, 3]));
            output.log_logs(&logs_request(&[1, 4]));
            output.log_metrics(&metrics_request());
            output.log_traces(&ExportTraceServiceRequest::default());
        });
        assert_eq!(
            events,
            [
                "Traces: resource spans: 2, spans: 5",
                "Logs: resource logs: 2, log records: 5",
                "Metrics: resource metrics: 2, metrics: 3, data points: 5",
                "Traces: resource spans: 0, spans: 0",
            ]
        );
    }

    fn string_attribute(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(AnyValueKind::StringValue(value.to_string())),
            }),
        }
    }

    #[test]
    fn normal_traces_log_one_line_for_each_span_after_the_summary() {
        let span = |name: &str, span_id: u8| Span {
            name: name.to_string(),
            trace_id: vec![0xab; 16],
            span_id: vec![span_id; 8],
            attributes: vec![string_attribute("peer.service", "db")],
            ..Default::default()
        };
        let request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![span("query", 1), span("fetch", 2)],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let events = capture(LevelFilter::INFO, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::Normal).log_traces(&request);
        });

        assert_eq!(
            events,
            [
                "Traces: resource spans: 1, spans: 2",
                "query abababababababababababababababab 0101010101010101 peer.service=db\n\
                 fetch abababababababababababababababab 0202020202020202 peer.service=db",
            ]
        );
    }

    #[test]
    fn normal_logs_log_one_line_for_each_record_after_the_summary() {
        let record = LogRecord {
            severity_text: "ERROR".to_string(),
            body: Some(AnyValue {
                value: Some(AnyValueKind::StringValue("disk full".to_string())),
            }),
            attributes: vec![string_attribute("host", "a")],
            ..Default::default()
        };
        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![record, LogRecord::default()],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let events = capture(LevelFilter::INFO, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::Normal).log_logs(&request);
        });

        assert_eq!(
            events,
            [
                "Logs: resource logs: 1, log records: 2",
                "ERROR disk full host=a\nUNSPECIFIED"
            ]
        );
    }

    #[test]
    fn normal_metrics_log_one_line_for_each_metric_after_the_summary() {
        let events = capture(LevelFilter::INFO, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::Normal).log_metrics(&metrics_request());
        });

        assert_eq!(
            events,
            [
                "Metrics: resource metrics: 2, metrics: 3, data points: 5",
                "cpu.usage (gauge, unit: 1) data points: 2\n\
                 requests (sum) data points: 3\n\
                 pending (empty) data points: 0",
            ]
        );
    }

    #[test]
    fn normal_omits_empty_bodies_but_detailed_prints_the_empty_request() {
        let output = OtlpDebugOutput::new(OtlpDebugVerbosity::Normal);
        let events = capture(LevelFilter::INFO, || {
            output.log_metrics(&ExportMetricsServiceRequest::default());
            output.log_logs(&ExportLogsServiceRequest::default());
            output.log_traces(&ExportTraceServiceRequest::default());
        });
        assert_eq!(
            events,
            [
                "Metrics: resource metrics: 0, metrics: 0, data points: 0",
                "Logs: resource logs: 0, log records: 0",
                "Traces: resource spans: 0, spans: 0",
            ]
        );

        let events = capture(LevelFilter::INFO, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::Detailed).log_traces(&ExportTraceServiceRequest::default());
        });
        assert_eq!(
            events,
            [
                "Traces: resource spans: 0, spans: 0",
                "ExportTraceServiceRequest {\n    resource_spans: [],\n}",
            ]
        );
    }

    #[test]
    fn detailed_traces_log_every_field_of_the_request_after_the_summary() {
        let request = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![Span {
                        name: "query".to_string(),
                        attributes: vec![string_attribute("peer.service", "db")],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };

        let events = capture(LevelFilter::INFO, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::Detailed).log_traces(&request);
        });

        assert_eq!(events.len(), 2);
        assert_eq!(events[0], "Traces: resource spans: 1, spans: 1");
        assert!(events[1].starts_with("ExportTraceServiceRequest {\n"));
        assert!(events[1].contains("name: \"query\""));
        assert!(events[1].contains("peer.service"));
        assert!(events[1].contains("trace_id"));
    }

    #[test]
    fn detailed_logs_and_metrics_log_every_field_after_the_summary() {
        let output = OtlpDebugOutput::new(OtlpDebugVerbosity::Detailed);
        let events = capture(LevelFilter::INFO, || {
            output.log_logs(&logs_request(&[1]));
            output.log_metrics(&metrics_request());
        });

        assert_eq!(events.len(), 4);
        assert_eq!(events[0], "Logs: resource logs: 1, log records: 1");
        assert!(events[1].starts_with("ExportLogsServiceRequest {\n"));
        assert!(events[1].contains("severity_number"));
        assert_eq!(events[2], "Metrics: resource metrics: 2, metrics: 3, data points: 5");
        assert!(events[3].starts_with("ExportMetricsServiceRequest {\n"));
        assert!(events[3].contains("name: \"cpu.usage\""));
    }

    #[test]
    fn a_verbosity_renders_only_the_parts_it_logs() {
        let renders_nothing = || -> String { panic!("this part must not be rendered") };
        let writes_nothing = |_: &mut String| -> fmt::Result { panic!("this part must not be rendered") };
        let writes_ok = |body: &mut String| body.write_str("\nbody");
        let summary = || "summary".to_string();

        let events = capture(LevelFilter::INFO, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::None).log_request(renders_nothing, writes_nothing, writes_nothing);
            OtlpDebugOutput::new(OtlpDebugVerbosity::Basic).log_request(summary, writes_nothing, writes_nothing);
            OtlpDebugOutput::new(OtlpDebugVerbosity::Normal).log_request(summary, writes_ok, writes_nothing);
            OtlpDebugOutput::new(OtlpDebugVerbosity::Detailed).log_request(summary, writes_nothing, writes_ok);
        });
        assert_eq!(events, ["summary", "summary", "body", "summary", "body"]);

        let events = capture(LevelFilter::WARN, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::Detailed).log_request(
                renders_nothing,
                writes_nothing,
                writes_nothing,
            );
        });
        assert!(events.is_empty());
    }

    #[test]
    fn escaping_leaves_clean_text_alone_and_escapes_the_rest() {
        assert_eq!(Escaped("plain text, ünïcode ok").to_string(), "plain text, ünïcode ok");
        assert_eq!(
            Escaped("line\nbreak\u{2028}end").to_string(),
            "line\\nbreak\\u{2028}end"
        );
        assert_eq!(Escaped("").to_string(), "");
    }

    #[test]
    fn a_large_normal_body_does_not_share_the_summary_event() {
        // A combined event can lose the summary when the body exceeds the syslog datagram limit (#3285).
        let events = capture(LevelFilter::INFO, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::Normal).log_logs(&logs_request(&[10_000]));
        });

        assert_eq!(events.len(), 2);
        assert_eq!(events[0], "Logs: resource logs: 1, log records: 10000");
        assert_eq!(events[1].lines().count(), 10_000);
        assert!(events[1].lines().all(|line| line == "UNSPECIFIED"));
    }

    #[test]
    fn detailed_output_is_never_truncated() {
        let mut request = traces_request(&[1]);
        request.resource_spans[0].scope_spans[0].spans[0].trace_id = vec![7; 10_000];

        let events = capture(LevelFilter::INFO, || {
            OtlpDebugOutput::new(OtlpDebugVerbosity::Detailed).log_traces(&request);
        });

        assert_eq!(events.len(), 2);
        assert_eq!(events[0], "Traces: resource spans: 1, spans: 1");
        // Pretty-printing writes a line for each byte, and every one of them is there.
        assert!(events[1].lines().filter(|line| line.trim() == "7,").count() >= 10_000);
        assert!(events[1].ends_with('}'));
    }
}
