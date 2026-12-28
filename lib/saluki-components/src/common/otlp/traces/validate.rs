//! Validation of the identifiers in an OTLP traces export request.
//!
//! OTLP allows an identifier to be empty, or to have its full length: 16 bytes for a trace ID and 8 bytes for a span ID.
//! Protobuf decoding accepts any length, so the source checks the lengths before it translates the request.

use otlp_protos::opentelemetry::proto::collector::trace::v1::ExportTraceServiceRequest;
use otlp_protos::opentelemetry::proto::trace::v1::Span;

use crate::common::otlp::bad_request::{BadRequestError, IdKind};

const TRACE_ID_LEN: usize = 16;
const SPAN_ID_LEN: usize = 8;

/// Checks the trace, span, parent span, and link identifiers of every span in `request`.
///
/// # Errors
///
/// If an identifier is neither empty nor of its full length, a [`BadRequestError`] names the first such identifier.
pub fn validate_trace_ids(request: &ExportTraceServiceRequest) -> Result<(), BadRequestError> {
    request
        .resource_spans
        .iter()
        .flat_map(|resource_spans| &resource_spans.scope_spans)
        .flat_map(|scope_spans| &scope_spans.spans)
        .try_for_each(validate_span_ids)
}

fn validate_span_ids(span: &Span) -> Result<(), BadRequestError> {
    check_id(IdKind::TraceId, "trace ID", &span.trace_id, TRACE_ID_LEN)?;
    check_id(IdKind::SpanId, "span ID", &span.span_id, SPAN_ID_LEN)?;
    check_id(IdKind::SpanId, "parent span ID", &span.parent_span_id, SPAN_ID_LEN)?;
    span.links.iter().try_for_each(|link| {
        check_id(IdKind::TraceId, "span link trace ID", &link.trace_id, TRACE_ID_LEN)?;
        check_id(IdKind::SpanId, "span link span ID", &link.span_id, SPAN_ID_LEN)
    })
}

fn check_id(kind: IdKind, field: &'static str, id: &[u8], expected: usize) -> Result<(), BadRequestError> {
    if id.is_empty() || id.len() == expected {
        Ok(())
    } else {
        Err(BadRequestError::InvalidId {
            kind,
            field,
            length: id.len(),
            expected,
        })
    }
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::trace::v1::{span::Link, ResourceSpans, ScopeSpans};

    use super::*;

    fn request_with(span: Span) -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![Span::default(), span],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    fn valid_span() -> Span {
        Span {
            trace_id: vec![1; TRACE_ID_LEN],
            span_id: vec![1; SPAN_ID_LEN],
            parent_span_id: vec![1; SPAN_ID_LEN],
            links: vec![Link {
                trace_id: vec![1; TRACE_ID_LEN],
                span_id: vec![1; SPAN_ID_LEN],
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Returns the field and the length that the validation rejects, if it does.
    fn rejection(span: Span) -> Option<(&'static str, usize)> {
        match validate_trace_ids(&request_with(span)) {
            Ok(()) => None,
            Err(BadRequestError::InvalidId { field, length, .. }) => Some((field, length)),
            Err(error) => panic!("unexpected error: {error}"),
        }
    }

    #[test]
    fn a_request_without_spans_is_valid() {
        assert!(validate_trace_ids(&ExportTraceServiceRequest::default()).is_ok());
    }

    #[test]
    fn full_length_and_empty_ids_are_valid() {
        assert_eq!(rejection(valid_span()), None);
        assert_eq!(rejection(Span::default()), None);
    }

    #[test]
    fn a_trace_id_must_be_empty_or_16_bytes() {
        for length in [8, 15, 17] {
            let span = Span {
                trace_id: vec![1; length],
                ..valid_span()
            };
            assert_eq!(rejection(span), Some(("trace ID", length)));
        }
    }

    #[test]
    fn a_span_id_must_be_empty_or_8_bytes() {
        for length in [4, 9] {
            let span = Span {
                span_id: vec![1; length],
                ..valid_span()
            };
            assert_eq!(rejection(span), Some(("span ID", length)));
        }
    }

    #[test]
    fn a_parent_span_id_must_be_empty_or_8_bytes() {
        for length in [4, 9] {
            let span = Span {
                parent_span_id: vec![1; length],
                ..valid_span()
            };
            assert_eq!(rejection(span), Some(("parent span ID", length)));
        }
    }

    #[test]
    fn link_ids_follow_the_same_rules() {
        let link = |trace_id: Vec<u8>, span_id: Vec<u8>| Span {
            links: vec![Link {
                trace_id,
                span_id,
                ..Default::default()
            }],
            ..valid_span()
        };

        assert_eq!(
            rejection(link(vec![1; 8], vec![1; SPAN_ID_LEN])),
            Some(("span link trace ID", 8))
        );
        assert_eq!(
            rejection(link(vec![1; TRACE_ID_LEN], vec![1; 4])),
            Some(("span link span ID", 4))
        );
        assert_eq!(rejection(link(Vec::new(), Vec::new())), None);
    }

    #[test]
    fn an_invalid_id_in_a_later_resource_rejects_the_request() {
        let mut request = request_with(valid_span());
        request.resource_spans.push(
            request_with(Span {
                span_id: vec![1; 4],
                ..valid_span()
            })
            .resource_spans
            .remove(0),
        );

        assert!(validate_trace_ids(&request).is_err());
    }
}
