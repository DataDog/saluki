//! The fixture of the `otlp-traces-filters-replacement` case: one probe for each setting that drops a trace, rewrites a tag, or
//! turns off a scrub that is on by default.
//!
//! Every probe is a trace of its own, and the case configures every setting for both sides:
//!
//! - **Filters** (`checkout-flt`): a trace is dropped by its root only. Five traces each break one rule, and two traces
//!   keep their root and carry the tags of a broken rule on a child.
//! - **Replacement** (`checkout-rpl`): a root holds the one value that a rule rewrites.
//! - **Peer tags** (`checkout-peer`): a client root holds the tag that the case names as a peer tag.
//! - **Scrubs that are off**: the cache, document store and card probes of the obfuscation fixture, which keep their
//!   own services.
//! - **SQL** (`checkout-sql`): a query that the normalize-only mode rewrites and leaves its literals in.
//!
//! Every root carries the tags that pass the tag filters, so that a trace that the filters drop is a trace that a probe
//! chose to break.

use otlp_protos::opentelemetry::proto::trace::v1::span::SpanKind;

use super::{
    obfuscation::{cache_traces, card_traces, event, json_traces, resources},
    probe_request, ProbeSpan,
};
use crate::common::{kv, string};

/// The seed of the traces of `filters_replacement_fixture`: trace `n`, counted from 1, has the seed `FILTERS_SEED + n`.
const FILTERS_SEED: u32 = 0x1200;

/// The service of the probes of the filters.
const FILTER_SERVICE: &str = "checkout-flt";

/// The service of the probes of the replacement rules.
const REPLACE_SERVICE: &str = "checkout-rpl";

/// The service of the probe of the peer tag.
const PEER_SERVICE: &str = "checkout-peer";

/// The service of the probe of SQL.
const SQL_SERVICE: &str = "checkout-sql";

/// The service of the probe that shows that onboarding ran.
const SSI_SERVICE: &str = "probe-ssi";

/// The value of `probe.tier` that the filter `require` rule accepts.
const PASSING_TIER: &str = "gold";

/// The value of `probe.region` that the regex `require` rule accepts.
const PASSING_REGION: &str = "eu-west";

/// The route that the `ignore_resources` rule drops, as a root with the method `GET`.
const HEALTH_ROUTE: &str = "/health";

/// The text that the `*` replacement rule rewrites. It is not the secret of the obfuscation probes, so a probe that keeps
/// its raw command is not rewritten.
const STAR_TOKEN: &str = "star-7f3a";

/// A query that the normalize-only mode of the SQL obfuscator rewrites, and that keeps its literals.
///
/// The Agent test `TestSQLLexerNormalization` in `pkg/obfuscate/sql_test.go` holds this query as
/// `normalization with remove space between parentheses`. With the default settings, the normalizer puts a space
/// inside each pair of parentheses:
/// `SELECT * FROM users WHERE id = 1 AND ( name = 'test' OR name = 'test2' )`.
const SQL_QUERY: &str = "SELECT * FROM users WHERE id = 1 AND (name = 'test' OR name = 'test2')";

/// The services of the probes of the obfuscation fixture that the case runs with their scrub turned off: one for each
/// of Redis, Valkey, Memcached, MongoDB, Elasticsearch, OpenSearch and the card scan.
const SCRUB_OFF_SERVICES: [&str; 7] = [
    "probe-obf-redis-raw-command",
    "probe-obf-valkey-raw-command",
    "probe-obf-memcached-command",
    "probe-obf-mongodb-query",
    "probe-obf-elasticsearch-body",
    "probe-obf-opensearch-body",
    "probe-obf-card-sixteen",
];

/// A span with the operation name `name`, which is also its OTLP name and so its resource, unless an attribute sets one.
fn named(service: &'static str, name: &'static str, kind: SpanKind) -> ProbeSpan {
    ProbeSpan::new(service, name, kind).with_attribute("operation.name", string(name))
}

/// A root with the filter tags `tier` and `region`.
fn root_tagged(service: &'static str, name: &'static str, kind: SpanKind, tier: &str, region: &str) -> ProbeSpan {
    named(service, name, kind).with_strings(&[("probe.tier", tier), ("probe.region", region)])
}

/// A root that passes every tag filter.
fn root(service: &'static str, name: &'static str, kind: SpanKind) -> ProbeSpan {
    root_tagged(service, name, kind, PASSING_TIER, PASSING_REGION)
}

/// A trace of a `SERVER` root, which breaks one filter rule, and an `INTERNAL` child named `child` that breaks none.
fn target(root: ProbeSpan, child: &'static str) -> Vec<ProbeSpan> {
    vec![root, named(FILTER_SERVICE, child, SpanKind::Internal).child_of(1)]
}

/// The probes of the filters.
///
/// The traces that the filters keep come first. Five traces each break one rule of the root, in order: `require`,
/// `reject`, regex `require`, regex `reject` and `ignore_resources`.
fn filter_traces() -> Vec<Vec<ProbeSpan>> {
    let server = |name| root(FILTER_SERVICE, name, SpanKind::Server);
    vec![
        // A child that has the tags of every `reject` rule and lacks the tags of every `require` rule. Only the root counts.
        vec![
            server("flt.survivor"),
            named(FILTER_SERVICE, "flt.survivor.child_targets", SpanKind::Internal)
                .child_of(1)
                .with_strings(&[
                    ("probe.block", "yes"),
                    ("probe.user", "bot-1"),
                    ("probe.region", "us-east"),
                ]),
        ],
        // A child with the resource of the `ignore_resources` rule. Only the resource of the root counts.
        vec![
            server("flt.ignore.survivor"),
            named(FILTER_SERVICE, "flt.ignore.survivor_child", SpanKind::Server)
                .child_of(1)
                .with_strings(&[("http.request.method", "GET"), ("http.route", HEALTH_ROUTE)]),
        ],
        target(
            root_tagged(
                FILTER_SERVICE,
                "flt.require.target",
                SpanKind::Server,
                "silver",
                PASSING_REGION,
            ),
            "flt.require.target_child",
        ),
        target(
            server("flt.reject.target").with_strings(&[("probe.block", "yes")]),
            "flt.reject.target_child",
        ),
        target(
            root_tagged(
                FILTER_SERVICE,
                "flt.regex_require.target",
                SpanKind::Server,
                PASSING_TIER,
                "us-east",
            ),
            "flt.regex_require.target_child",
        ),
        target(
            server("flt.regex_reject.target").with_strings(&[("probe.user", "bot-7")]),
            "flt.regex_reject.target_child",
        ),
        target(
            server("flt.ignore.target").with_strings(&[("http.request.method", "GET"), ("http.route", HEALTH_ROUTE)]),
            "flt.ignore.target_child",
        ),
    ]
}

/// The probes of the replacement rules: a `SERVER` root for each rule, with the one value that the rule rewrites.
///
/// - `rpl.resource` has the resource `GET /rpl/u-7f3a/profile`.
/// - `rpl.tag` has a secret in a tag that a rule names.
/// - `rpl.url` has a token in the query of `http.url`.
/// - `rpl.groups` has a tag that its rule rewrites by capture groups.
/// - `rpl.star` has text in a tag and in an attribute of an event, and the `*` rule rewrites both.
/// - `rpl.hidden` has the same text under a key that the `*` rule skips.
fn replace_traces() -> Vec<Vec<ProbeSpan>> {
    let server = |name| root(REPLACE_SERVICE, name, SpanKind::Server);
    vec![
        vec![server("rpl.resource")
            .with_strings(&[("http.request.method", "GET"), ("http.route", "/rpl/u-7f3a/profile")])],
        vec![server("rpl.tag").with_strings(&[("probe.secret", "canary-0a1b-xyz")])],
        vec![server("rpl.url").with_strings(&[("http.url", "https://example.com/rpl?token=canary-7f3a&x=1")])],
        vec![server("rpl.groups").with_strings(&[("probe.order", "alpha-beta")])],
        vec![server("rpl.star")
            .with_strings(&[("probe.note", &format!("card {STAR_TOKEN} here"))])
            .with_event(event("rpl.event", vec![kv("probe.note", string(STAR_TOKEN))]))],
        vec![server("rpl.hidden").with_strings(&[("_probe.hidden", STAR_TOKEN)])],
    ]
}

/// The probes of the obfuscation fixture that run with their scrub off, each with the tags that pass the filters.
///
/// Every probe is the only span of its trace, and holds the secret of the obfuscation fixture, so that a scrub that
/// runs anyway shows in its value.
fn scrub_off_traces() -> Vec<Vec<ProbeSpan>> {
    let traces: Vec<Vec<ProbeSpan>> = [cache_traces(), json_traces(), card_traces()]
        .into_iter()
        .flatten()
        .filter(|trace| SCRUB_OFF_SERVICES.contains(&trace[0].service))
        .map(|trace| {
            assert_eq!(trace.len(), 1, "a probe of the obfuscation fixture is one span");
            trace
                .into_iter()
                .map(|span| span.with_strings(&[("probe.tier", PASSING_TIER), ("probe.region", PASSING_REGION)]))
                .collect()
        })
        .collect();
    assert_eq!(
        traces.len(),
        SCRUB_OFF_SERVICES.len(),
        "a probe of a service is missing"
    );
    traces
}

/// All the traces of the fixture.
fn traces() -> Vec<Vec<ProbeSpan>> {
    let mut traces = filter_traces();
    traces.extend(replace_traces());
    traces.push(vec![
        root(PEER_SERVICE, "peer.custom", SpanKind::Client).with_strings(&[("custom.peer", "peer-z")])
    ]);
    traces.extend(scrub_off_traces());
    traces.push(vec![root(SQL_SERVICE, "sql.normalize", SpanKind::Client)
        .with_strings(&[("db.system", "postgresql"), ("db.statement", SQL_QUERY)])]);
    traces.push(vec![root(SSI_SERVICE, "ssi.root", SpanKind::Server)]);
    traces
}

/// The spans of the services `checkout-*`, `probe-obf-*` and `probe-ssi`.
///
/// The fixture holds 23 traces and 30 spans. The filters drop five traces and ten spans, so a side that applies them
/// holds 18 traces and 20 spans.
pub fn filters_replacement_fixture() -> Vec<u8> {
    let traces = traces();
    probe_request(&resources(&traces), FILTERS_SEED, &traces)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use otlp_protos::opentelemetry::proto::{
        collector::trace::v1::ExportTraceServiceRequest,
        common::v1::{any_value::Value, KeyValue},
        trace::v1::Span,
    };
    use prost::Message as _;

    use super::{
        super::obfuscation::{CANARY, CARD},
        *,
    };

    /// Returns each span of `filters_replacement_fixture` and the `service.name` of its resource.
    fn spans() -> Vec<(String, Span)> {
        let request = ExportTraceServiceRequest::decode(filters_replacement_fixture().as_slice()).unwrap();
        request
            .resource_spans
            .iter()
            .flat_map(|resource_spans| {
                let service = resource_spans
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes
                    .iter()
                    .find(|attribute| attribute.key == "service.name")
                    .and_then(|attribute| match &attribute.value.as_ref()?.value {
                        Some(Value::StringValue(service)) => Some(service.clone()),
                        _ => None,
                    })
                    .expect("a resource has a service.name");
                resource_spans.scope_spans[0]
                    .spans
                    .iter()
                    .map(move |span| (service.clone(), span.clone()))
            })
            .collect()
    }

    fn attribute<'a>(attributes: &'a [KeyValue], key: &str) -> Option<&'a str> {
        attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .and_then(|attribute| match &attribute.value.as_ref()?.value {
                Some(Value::StringValue(value)) => Some(value.as_str()),
                _ => None,
            })
    }

    /// The operation name of `span`: its `operation.name`, or its OTLP name.
    fn operation(span: &Span) -> &str {
        attribute(&span.attributes, "operation.name").unwrap_or(&span.name)
    }

    /// The resource that both sides derive for `span`: the method and the route of a `SERVER` span, else its OTLP name.
    fn resource(span: &Span) -> String {
        match (
            attribute(&span.attributes, "http.request.method"),
            attribute(&span.attributes, "http.route"),
        ) {
            (Some(method), Some(route)) if span.kind == SpanKind::Server as i32 => format!("{method} {route}"),
            _ => span.name.clone(),
        }
    }

    /// Whether a string attribute of `span` meets `predicate`.
    fn holds(span: &Span, predicate: impl Fn(&str) -> bool) -> bool {
        span.attributes
            .iter()
            .any(|attribute| match attribute.value.as_ref().map(|value| &value.value) {
                Some(Some(Value::StringValue(value))) => predicate(value),
                _ => false,
            })
    }

    fn is_root(span: &Span) -> bool {
        span.parent_span_id.is_empty()
    }

    /// The rule of the case that drops the trace of `root`, if one does: the rules of `datadog.yaml`, as the Agent
    /// applies them to a root.
    fn dropped_by(root: &Span) -> Option<&'static str> {
        let tag = |key| attribute(&root.attributes, key);
        if resource(root) == format!("GET {HEALTH_ROUTE}") {
            Some("ignore_resources")
        } else if tag("probe.block") == Some("yes") {
            Some("filter_tags.reject")
        } else if tag("probe.tier") != Some(PASSING_TIER) {
            Some("filter_tags.require")
        } else if tag("probe.user").is_some_and(|user| user.starts_with("bot-")) {
            Some("filter_tags_regex.reject")
        } else if !tag("probe.region").is_some_and(|region| region.starts_with("eu-")) {
            Some("filter_tags_regex.require")
        } else {
            None
        }
    }

    /// The IDs of the traces that a rule of the case drops.
    fn dropped_traces(spans: &[(String, Span)]) -> HashSet<Vec<u8>> {
        spans
            .iter()
            .filter(|(_, span)| is_root(span) && dropped_by(span).is_some())
            .map(|(_, span)| span.trace_id.clone())
            .collect()
    }

    #[test]
    fn the_counts_match_the_case() {
        let spans = spans();
        let traces: HashSet<&[u8]> = spans.iter().map(|(_, span)| span.trace_id.as_slice()).collect();
        assert_eq!(traces.len(), 23);
        assert_eq!(spans.len(), 30);

        // The Agent drops the traces that a rule drops, with their spans.
        let dropped = dropped_traces(&spans);
        assert_eq!(dropped.len(), 5);
        let kept = spans
            .iter()
            .filter(|(_, span)| !dropped.contains(&span.trace_id))
            .count();
        assert_eq!(kept, 20);
    }

    #[test]
    fn the_stats_groups_match_the_case() {
        // A top-level or measured span, with no other span of its service and operation name, is a group. With the
        // marking by span kind, a root is top-level whatever its kind, and a `SERVER`, `CLIENT`, `PRODUCER` or
        // `CONSUMER` span is top-level or measured. An `INTERNAL` span that is not a root has no group.
        let spans = spans();
        let groups = |keep: &dyn Fn(&Span) -> bool| {
            spans
                .iter()
                .filter(|(_, span)| keep(span))
                .filter(|(_, span)| {
                    is_root(span)
                        || [
                            SpanKind::Server,
                            SpanKind::Client,
                            SpanKind::Producer,
                            SpanKind::Consumer,
                        ]
                        .into_iter()
                        .any(|kind| span.kind == kind as i32)
                })
                .map(|(service, span)| (service.clone(), operation(span).to_string(), resource(span)))
                .collect::<Vec<_>>()
        };

        let all = groups(&|_| true);
        assert_eq!(
            all.iter().collect::<HashSet<_>>().len(),
            all.len(),
            "two spans share a group"
        );
        assert_eq!(all.len(), 24);

        let dropped = dropped_traces(&spans);
        assert_eq!(groups(&|span| !dropped.contains(&span.trace_id)).len(), 19);
    }

    #[test]
    fn each_target_breaks_one_rule_and_every_other_root_passes() {
        let mut targets = Vec::new();
        for (_, span) in spans() {
            if !is_root(&span) {
                continue;
            }
            match dropped_by(&span) {
                Some(rule) => targets.push((operation(&span).to_string(), rule)),
                None => assert!(
                    !operation(&span).ends_with(".target"),
                    "{} breaks no rule, and it is named as a target",
                    operation(&span)
                ),
            }
        }
        assert_eq!(
            targets,
            [
                ("flt.require.target".to_string(), "filter_tags.require"),
                ("flt.reject.target".to_string(), "filter_tags.reject"),
                ("flt.regex_require.target".to_string(), "filter_tags_regex.require"),
                ("flt.regex_reject.target".to_string(), "filter_tags_regex.reject"),
                ("flt.ignore.target".to_string(), "ignore_resources"),
            ]
        );
    }

    #[test]
    fn a_child_never_decides_a_filter() {
        let spans = spans();
        let child = |name: &str| {
            spans
                .iter()
                .map(|(_, span)| span)
                .find(|span| operation(span) == name)
                .unwrap()
        };

        // The child of the survivor holds the tags of every `reject` rule, and lacks the tags of every `require` rule.
        let survivor = child("flt.survivor.child_targets");
        assert_eq!(attribute(&survivor.attributes, "probe.block"), Some("yes"));
        assert_eq!(attribute(&survivor.attributes, "probe.user"), Some("bot-1"));
        assert_eq!(attribute(&survivor.attributes, "probe.region"), Some("us-east"));
        assert_eq!(attribute(&survivor.attributes, "probe.tier"), None);
        assert_eq!(dropped_by(survivor), Some("filter_tags.reject"));

        // The child of the ignore survivor has the resource that the rule drops, and its root has not.
        let ignore_child = child("flt.ignore.survivor_child");
        assert_eq!(resource(ignore_child), "GET /health");
        assert_ne!(resource(child("flt.ignore.survivor")), "GET /health");

        // Each child hangs below the root of its trace.
        for (_, span) in &spans {
            if !is_root(span) {
                let parent = spans
                    .iter()
                    .map(|(_, other)| other)
                    .find(|other| other.span_id == span.parent_span_id);
                let parent = parent.expect("a child has its parent in the fixture");
                assert_eq!(parent.trace_id, span.trace_id);
                assert!(is_root(parent));
            }
        }
    }

    #[test]
    fn the_operation_names_of_the_named_probes_are_unique() {
        // The probes of the obfuscation fixture have no operation name of their own: their services name them.
        let spans = spans();
        let names: Vec<&str> = spans
            .iter()
            .filter_map(|(_, span)| attribute(&span.attributes, "operation.name"))
            .collect();
        assert_eq!(names.iter().collect::<HashSet<_>>().len(), names.len());
        assert_eq!(names.len(), 30 - SCRUB_OFF_SERVICES.len());
    }

    #[test]
    fn the_replacement_probes_hold_what_their_rule_rewrites() {
        let spans = spans();
        let probe = |name: &str| {
            let (service, span) = spans.iter().find(|(_, span)| operation(span) == name).unwrap();
            assert_eq!(service, REPLACE_SERVICE);
            span
        };

        assert_eq!(resource(probe("rpl.resource")), "GET /rpl/u-7f3a/profile");
        assert_eq!(
            attribute(&probe("rpl.tag").attributes, "probe.secret"),
            Some("canary-0a1b-xyz")
        );
        assert_eq!(
            attribute(&probe("rpl.url").attributes, "http.url"),
            Some("https://example.com/rpl?token=canary-7f3a&x=1")
        );
        assert_eq!(
            attribute(&probe("rpl.groups").attributes, "probe.order"),
            Some("alpha-beta")
        );
        assert_eq!(
            attribute(&probe("rpl.hidden").attributes, "_probe.hidden"),
            Some(STAR_TOKEN)
        );

        let star = probe("rpl.star");
        assert_eq!(attribute(&star.attributes, "probe.note"), Some("card star-7f3a here"));
        assert_eq!(star.events.len(), 1);
        assert_eq!(attribute(&star.events[0].attributes, "probe.note"), Some(STAR_TOKEN));
    }

    #[test]
    fn the_scrub_off_probes_keep_the_secret_of_the_obfuscation_fixture() {
        let spans = spans();
        for service in SCRUB_OFF_SERVICES {
            let held: Vec<&Span> = spans
                .iter()
                .filter(|(held, _)| held == service)
                .map(|(_, span)| span)
                .collect();
            assert_eq!(held.len(), 1, "{service}");
            let span = held[0];
            assert_eq!(
                attribute(&span.attributes, "probe.tier"),
                Some(PASSING_TIER),
                "{service}"
            );
            assert_eq!(
                attribute(&span.attributes, "probe.region"),
                Some(PASSING_REGION),
                "{service}"
            );
            let holds_secret = holds(span, |value| value.contains(CANARY) || value == CARD);
            assert!(holds_secret, "{service} holds no secret");
        }
    }

    #[test]
    fn the_star_text_is_not_the_secret_of_the_obfuscation_fixture() {
        // The `*` rule would rewrite a raw command that holds its pattern, and the raw command could not tell a scrub that
        // runs from a rule that rewrites.
        assert!(!CANARY.contains(STAR_TOKEN));
        assert!(!STAR_TOKEN.contains(CANARY));
        for (service, span) in spans() {
            if service.starts_with("probe-obf-") {
                assert!(
                    !holds(&span, |value| value.contains(STAR_TOKEN)),
                    "{service} holds the text of the `*` rule"
                );
            }
        }
    }

    #[test]
    fn the_sql_probe_has_a_query_that_normalizes_and_keeps_its_literals() {
        let (_, span) = spans().into_iter().find(|(service, _)| service == SQL_SERVICE).unwrap();
        assert_eq!(attribute(&span.attributes, "db.statement"), Some(SQL_QUERY));
        // The literals stay in the normalized query, so the case can tell a normalizer from an obfuscator.
        assert!(SQL_QUERY.contains("id = 1") && SQL_QUERY.contains("'test'"));
        // The parentheses hold no space, so the normalized query differs from the raw one, which ADP keeps in `db.statement`.
        assert!(SQL_QUERY.contains("(name") && SQL_QUERY.contains("'test2')"));
    }

    #[test]
    fn span_ids_are_unique() {
        let spans = spans();
        let ids: HashSet<&[u8]> = spans.iter().map(|(_, span)| span.span_id.as_slice()).collect();
        assert_eq!(ids.len(), spans.len());
    }
}
