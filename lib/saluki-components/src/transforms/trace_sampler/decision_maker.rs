//! The sampling decision maker that a tracer sets upstream on the spans of an OTLP trace.
//!
//! The OTLP receiver of the Agent gives this decision maker to a trace that the client keeps, in place of the manual
//! decision maker `-4`. A Datadog SDK that exports OTLP sets it, for example after it applies a sampling rule.

use saluki_core::data_model::event::trace::{AttributeValueExt as _, Span};
use stringtheory::MetaString;

use crate::common::datadog::TAG_DECISION_MAKER;
use crate::common::otlp::traces::transform::W3C_TRACESTATE_META_KEY;

/// The tracestate member that holds the Datadog fields.
const TRACESTATE_DATADOG_KEY: &str = "dd";

/// The prefix of the decision maker field in the Datadog member of a tracestate.
const TRACESTATE_DECISION_MAKER_PREFIX: &str = "t.dm:";

/// Returns the decision maker that a tracer set upstream on `spans`, if any.
///
/// The `_dd.p.dm` tags of the spans come first, in span order. The decision maker in the W3C tracestate of each span
/// comes next, in span order. Only a well-formed decision maker counts, and it keeps its spelling. The first one with a
/// sampling mechanism other than 0 wins. Mechanism 0 is the startup fallback of a tracer, so the first decision maker
/// with it wins only when no other one exists.
///
/// This matches `tracerDecisionMaker` in the OTLP receiver of the Agent:
/// <https://github.com/DataDog/datadog-agent/blob/30c1a0d7743c448dd1657f28e0c1782732c76f07/pkg/trace/api/otlp.go#L643-L711>
pub(super) fn from_upstream(spans: &[Span]) -> Option<MetaString> {
    let span_tags = spans.iter().filter_map(|span| {
        let decision_maker = span.attributes.get(TAG_DECISION_MAKER)?.as_string()?;
        mechanism(decision_maker).map(|mechanism| (decision_maker.clone(), mechanism))
    });
    let tracestates = spans.iter().filter_map(|span| {
        let tracestate = span.attributes.get(W3C_TRACESTATE_META_KEY)?.as_string()?;
        let (decision_maker, mechanism) = from_tracestate(tracestate)?;
        Some((MetaString::from(decision_maker), mechanism))
    });

    let mut fallback = None;
    for (decision_maker, mechanism) in span_tags.chain(tracestates) {
        if mechanism != 0 {
            return Some(decision_maker);
        }
        fallback.get_or_insert(decision_maker);
    }
    fallback
}

/// Returns the decision maker in a W3C tracestate, and its sampling mechanism.
///
/// Only the first `dd` member of the tracestate counts. Its first well-formed `t.dm` field is the decision maker. For
/// example, `dd=s:2;t.dm:-12,other=value` holds the decision maker `-12`.
fn from_tracestate(tracestate: &str) -> Option<(&str, u32)> {
    let datadog = tracestate.split(',').find_map(|member| {
        let (key, value) = member.trim().split_once('=')?;
        (key == TRACESTATE_DATADOG_KEY).then_some(value)
    })?;
    datadog.split(';').find_map(|field| {
        let decision_maker = field.strip_prefix(TRACESTATE_DECISION_MAKER_PREFIX)?;
        mechanism(decision_maker).map(|mechanism| (decision_maker, mechanism))
    })
}

/// Returns the sampling mechanism of a decision maker, or `None` if the decision maker isn't well-formed.
///
/// A well-formed decision maker is `-` and the decimal digits of a `u32`, for example `-4` or `-04`.
fn mechanism(decision_maker: &str) -> Option<u32> {
    let digits = decision_maker.strip_prefix('-')?;
    // `u32::from_str` accepts a leading `+`, and the Agent doesn't.
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use saluki_core::data_model::event::trace::AttributeValue;

    use super::*;

    fn span_with(key: &str, value: AttributeValue) -> Span {
        let mut span = Span::default();
        span.attributes.insert(MetaString::from(key), value);
        span
    }

    fn tag(decision_maker: &str) -> Span {
        span_with(
            TAG_DECISION_MAKER,
            AttributeValue::String(MetaString::from(decision_maker)),
        )
    }

    fn tracestate(tracestate: &str) -> Span {
        span_with(
            W3C_TRACESTATE_META_KEY,
            AttributeValue::String(MetaString::from(tracestate)),
        )
    }

    #[test]
    fn mechanism_reads_a_dash_and_the_digits_of_a_u32() {
        let cases = [
            ("-4", Some(4)),
            ("-0", Some(0)),
            ("-00", Some(0)),
            ("-04", Some(4)),
            ("-4294967295", Some(u32::MAX)),
            ("-4294967296", None),
            ("4", None),
            ("--4", None),
            ("-+4", None),
            ("-", None),
            ("-4a", None),
            ("- 4", None),
            ("-4 ", None),
            ("", None),
        ];
        for (decision_maker, expected) in cases {
            assert_eq!(mechanism(decision_maker), expected, "{decision_maker:?}");
        }
    }

    #[test]
    fn tracestate_holds_the_first_valid_field_of_the_first_datadog_member() {
        let cases = [
            ("dd=s:2;t.dm:-12,other=value", Some(("-12", 12))),
            ("other=value, dd=t.dm:-3", Some(("-3", 3))),
            (" dd=t.dm:-3 ", Some(("-3", 3))),
            ("dd=t.dm:x;t.dm:-5", Some(("-5", 5))),
            ("dd=t.dm:-0", Some(("-0", 0))),
            // Only the first `dd` member counts.
            ("dd=s:1,dd=t.dm:-5", None),
            // The field isn't trimmed.
            ("dd=s:2; t.dm:-5", None),
            ("dd=t.dm:-5 ;s:2", None),
            ("ddx=t.dm:-5", None),
            ("dd =t.dm:-5", None),
            ("dd", None),
            ("", None),
        ];
        for (tracestate, expected) in cases {
            assert_eq!(from_tracestate(tracestate), expected, "{tracestate:?}");
        }
    }

    #[test]
    fn upstream_decision_maker_prefers_a_real_mechanism() {
        let cases: Vec<(&str, Vec<Span>, Option<&str>)> = vec![
            ("no spans", vec![], None),
            ("no decision maker", vec![Span::default()], None),
            ("span tag", vec![Span::default(), tag("-3")], Some("-3")),
            ("first span tag in span order", vec![tag("-3"), tag("-5")], Some("-3")),
            (
                "a span tag beats a tracestate",
                vec![tracestate("dd=t.dm:-5"), tag("-3")],
                Some("-3"),
            ),
            (
                "a tracestate beats a span tag of mechanism 0",
                vec![tag("-0"), tracestate("dd=t.dm:-5")],
                Some("-5"),
            ),
            (
                "the first mechanism 0 is the fallback",
                vec![tag("-00"), tag("-0"), tracestate("dd=t.dm:-0")],
                Some("-00"),
            ),
            (
                "a tracestate of mechanism 0 is the fallback",
                vec![tracestate("dd=t.dm:-0")],
                Some("-0"),
            ),
            (
                "invalid span tags don't count",
                vec![tag("4"), tag("-+4"), tag("-99999999999"), tag("-x")],
                None,
            ),
            (
                "an invalid span tag leaves the tracestate",
                vec![tag("4"), tracestate("dd=t.dm:-6")],
                Some("-6"),
            ),
            (
                "a numeric span tag doesn't count",
                vec![span_with(TAG_DECISION_MAKER, AttributeValue::Int(-3))],
                None,
            ),
            (
                "a second dd member doesn't count",
                vec![tracestate("dd=s:1,dd=t.dm:-6")],
                None,
            ),
        ];
        for (name, spans, expected) in cases {
            assert_eq!(from_upstream(&spans).as_deref(), expected, "{name}");
        }
    }
}
