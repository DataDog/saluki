//! The fixture of the `otlp-traces-obfuscation-features` case: one probe for each setting that the case moves off its default,
//! so that a side that ignores the setting sends another value.
//!
//! The probes belong to families, and each family has a service of its own, `probe-feat-<family>`, so that a case can
//! name the services that a known difference covers. A span has a name of its own, `feat.<family>.<variant>`, which is
//! also its operation name. Every trace holds one span. Each query, URL, command and number comes from a test of the
//! core agent in `pkg/obfuscate`, and the doc comment of its probe names the test.
//!
//! The case sets the sampling percentage of the OTLP receiver to 50. A probe is in the keep range, which the receiver
//! keeps, unless its doc comment says that it is in the drop range.

use otlp_protos::opentelemetry::proto::trace::v1::span::SpanKind;

use super::{span_in, ProbeSpan, Probes};
use crate::common::string;

/// The first seed of the traces of `obfuscation_features_fixture`. A trace has the seed of the first one that follows the seed
/// of the trace before it, and that has the decision of the receiver that the probe needs.
const FEATURES_SEED: u32 = 0x1100;

/// The service of the probes of SQL.
const SQL_SERVICE: &str = "probe-feat-sql";

/// The service of the probes of URLs.
const HTTP_SERVICE: &str = "probe-feat-http";

/// The service of the probes of the commands of a cache.
const CACHE_SERVICE: &str = "probe-feat-cache";

/// The service of the probes of the JSON bodies of document stores.
const JSON_SERVICE: &str = "probe-feat-json";

/// The service of the probes of values that look like a card number.
const CARD_SERVICE: &str = "probe-feat-card";

/// The service of the probe of a stack trace.
const STACK_SERVICE: &str = "probe-feat-stack";

/// The service of the probe of a component name.
const COMPONENT_SERVICE: &str = "probe-feat-component";

/// The service of the probe of a long resource.
const BIG_SERVICE: &str = "probe-feat-big";

/// The service of the probes of the rare sampler.
const RARE_SERVICE: &str = "probe-feat-rare";

/// Every service of the fixture, in the order of its probes.
const SERVICES: [&str; 9] = [
    SQL_SERVICE,
    HTTP_SERVICE,
    CACHE_SERVICE,
    JSON_SERVICE,
    CARD_SERVICE,
    STACK_SERVICE,
    COMPONENT_SERVICE,
    BIG_SERVICE,
    RARE_SERVICE,
];

/// The number of bytes of the resource of the long resource probe: more than the 5000 that the default allows, and fewer
/// than the 15000 that the `big_resource` feature allows.
const BIG_RESOURCE_BYTES: usize = 6000;

/// A JSON body for a document store, with a key that the case keeps, a key whose value it treats as SQL, and a key that
/// it obfuscates. This is `obfuscate.sql.json.basic` in `pkg/obfuscate/testdata/json_tests.xml`, with the keys `q` and
/// `n` for `query` and `hello`.
const JSON_BODY: &str = r#"{"q": "select * from table where id = 2", "n": "world", "hi": "there"}"#;

/// A probe of a database, a cache or a document store: a `CLIENT` span of `service` with the string attributes
/// `attributes`.
fn store(service: &'static str, name: &'static str, attributes: &[(&str, &str)]) -> Vec<ProbeSpan> {
    vec![span_in(service, name, SpanKind::Client).with_strings(attributes)]
}

/// A probe of a SQL query: a `CLIENT` span with the legacy attributes `db.system` and `db.statement`.
fn sql(name: &'static str, statement: &str) -> Vec<ProbeSpan> {
    store(
        SQL_SERVICE,
        name,
        &[("db.system", "postgresql"), ("db.statement", statement)],
    )
}

/// A probe of a URL: a `CLIENT` span with the attribute `url.full`.
fn url(name: &'static str, url: &str) -> Vec<ProbeSpan> {
    store(HTTP_SERVICE, name, &[("url.full", url)])
}

/// A probe with a value that may look like a card number: an `INTERNAL` span with the string attribute `key`.
fn card(name: &'static str, key: &str, value: &str) -> Vec<ProbeSpan> {
    vec![span_in(CARD_SERVICE, name, SpanKind::Internal).with_strings(&[(key, value)])]
}

/// A `SERVER` span of `RARE_SERVICE`.
fn rare(name: &'static str) -> ProbeSpan {
    span_in(RARE_SERVICE, name, SpanKind::Server)
}

/// The probes of `obfuscation_features_fixture`.
fn obfuscation_features_probes() -> Probes {
    let mut probes = Probes::new(FEATURES_SEED);

    // The options of the SQL obfuscator. Each query comes from a test of the core agent in `pkg/obfuscate/sql_test.go`.
    // `TestKeepSQLAlias` keeps the alias, and `TestSQLTableFinderAndReplaceDigits` replaces the digits of a name and
    // collects the names of the tables. `TestDollarQuotedFunc` obfuscates the body of a function in a dollar-quoted
    // string.
    probes.in_keep_range(sql("feat.sql.alias", "SELECT username AS person FROM users WHERE id=4"));
    probes.in_keep_range(sql(
        "feat.sql.digits",
        "SELECT host, status FROM ec2_status WHERE org_id = 42",
    ));
    probes.in_keep_range(sql(
        "feat.sql.dollar",
        "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
    ));
    probes.in_keep_range(sql("feat.sql.tables", "select * from users where id = 42"));

    // The URL obfuscation of `TestObfuscateHTTP` in `pkg/obfuscate/http_test.go`, with the query string and the digits of
    // the path both removed. The escaped path has a percent-escape of a letter, which decodes to a path with no digit.
    // The core agent leaves the escape as it is, and the control has the same path with the letter.
    probes.in_keep_range(url(
        "feat.http.query",
        "https://example.com/feat/query?page=2&sort=name",
    ));
    probes.in_keep_range(url("feat.http.digits", "https://example.com/feat/42/items"));
    probes.in_keep_range(url("feat.http.escaped", "https://example.com/feat/a%41b/items"));
    probes.in_keep_range(url("feat.http.plain", "https://example.com/feat/aAb/items"));

    // The commands of a cache. `TestRemoveAllRedisArgs` in `redis_test.go` removes every argument of a Redis command, and
    // `TestObfuscateMemcachedKeepCommand` in `memcached_test.go` keeps the command of a memcached request and drops its
    // value. A Valkey command takes the same path as a Redis command, and its span needs the type, which no `db.system`
    // gives.
    probes.in_keep_range(store(
        CACHE_SERVICE,
        "feat.cache.redis",
        &[("db.system", "redis"), ("redis.raw_command", "SET key value")],
    ));
    probes.in_keep_range(store(
        CACHE_SERVICE,
        "feat.cache.valkey",
        &[
            ("span.type", "valkey"),
            ("db.system", "valkey"),
            ("valkey.raw_command", "SET key value"),
        ],
    ));
    probes.in_keep_range(store(
        CACHE_SERVICE,
        "feat.cache.memcached",
        &[
            ("db.system", "memcached"),
            ("memcached.command", "set mykey 0 60 5\r\nvalue"),
        ],
    ));

    // The bodies of document stores. The case keeps the value of `n` and treats the value of `q` as SQL.
    probes.in_keep_range(store(
        JSON_SERVICE,
        "feat.json.mongodb",
        &[("db.system", "mongodb"), ("mongodb.query", JSON_BODY)],
    ));
    probes.in_keep_range(store(
        JSON_SERVICE,
        "feat.json.elasticsearch",
        &[("db.system", "elasticsearch"), ("elasticsearch.body", JSON_BODY)],
    ));

    // Values that look like a card number. The case checks the Luhn sum, so a valid number becomes `?` and one that
    // fails the sum stays. The case also lists the key `payment.kept`, whose value stays.
    probes.in_keep_range(card("feat.card.valid", "payment.card", "4111111111111111"));
    probes.in_keep_range(card("feat.card.invalid", "payment.card", "4111111111111112"));
    probes.in_keep_range(card("feat.card.kept", "payment.kept", "4111111111111111"));

    // A stack trace, which the case replaces with `?`.
    probes.in_keep_range(vec![span_in(STACK_SERVICE, "feat.stack.trace", SpanKind::Internal)
        .with_strings(&[("error.stack", "ProbeError: probe\n\tat probe.run (probe.js:1:1)")])]);

    // The `component` of a span names it, when the `component2name` feature is on.
    probes.in_keep_range(vec![span_in(COMPONENT_SERVICE, "feat.component", SpanKind::Internal)
        .with_attribute("component", string("probe-http-lib"))]);

    // A resource with more bytes than the default allows.
    probes.in_keep_range(vec![span_in(BIG_SERVICE, "feat.big", SpanKind::Internal)
        .with_attribute("resource.name", string(&"x".repeat(BIG_RESOURCE_BYTES)))]);

    // The rare sampler keeps a trace with a signature that it has not seen, in the keep range and in the drop range.
    probes.in_keep_range(vec![rare("feat.rare.keep")]);
    probes.in_drop_range(vec![rare("feat.rare.drop")]);

    // Two traces of the drop range that differ in the status code only. The core agent includes a status code that
    // is a string in the signature, so it keeps both. An implementation that leaves the code out keeps the first
    // only. A status code of 500 or more can set the error flag, so the codes are 200 and 404.
    for status_code in ["200", "404"] {
        probes.in_drop_range(vec![
            rare("feat.rare.status").with_attribute("http.response.status_code", string(status_code))
        ]);
    }

    probes
}

/// Spans of the services `probe-feat-sql`, `probe-feat-http`, `probe-feat-cache`, `probe-feat-json`, `probe-feat-card`,
/// `probe-feat-stack`, `probe-feat-component`, `probe-feat-big` and `probe-feat-rare`, with one probe for each setting
/// that the `otlp-traces-obfuscation-features` case sets.
///
/// There are 23 traces and 23 spans. Every trace is in the keep range, except for the three of the rare sampler that
/// are in the drop range.
pub fn obfuscation_features_fixture() -> Vec<u8> {
    obfuscation_features_probes().request(&SERVICES)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};

    use otlp_protos::opentelemetry::proto::{
        collector::trace::v1::ExportTraceServiceRequest, common::v1::any_value::Value, trace::v1::Span,
    };
    use prost::Message as _;

    use super::*;

    /// Returns each span of the fixture with the `service.name` of the resource that holds it.
    fn spans() -> Vec<(String, Span)> {
        let request = ExportTraceServiceRequest::decode(obfuscation_features_fixture().as_slice()).unwrap();
        request
            .resource_spans
            .iter()
            .flat_map(|resource_spans| {
                let service = match resource_spans
                    .resource
                    .as_ref()
                    .unwrap()
                    .attributes
                    .iter()
                    .find(|attribute| attribute.key == "service.name")
                    .and_then(|attribute| attribute.value.as_ref()?.value.clone())
                {
                    Some(Value::StringValue(service)) => service,
                    other => panic!("unexpected service {other:?}"),
                };
                resource_spans.scope_spans[0]
                    .spans
                    .iter()
                    .map(move |span| (service.clone(), span.clone()))
            })
            .collect()
    }

    fn string_attribute(span: &Span, key: &str) -> Option<String> {
        span.attributes
            .iter()
            .find(|attribute| attribute.key == key)
            .and_then(|attribute| match &attribute.value.as_ref()?.value {
                Some(Value::StringValue(value)) => Some(value.clone()),
                _ => None,
            })
    }

    fn span_named(name: &str) -> Span {
        let mut matching = spans().into_iter().filter(|(_, span)| span.name == name);
        let found = matching.next().unwrap_or_else(|| panic!("no span named {name}"));
        assert!(matching.next().is_none(), "more than one span named {name}");
        found.1
    }

    #[test]
    fn the_counts_match_the_case() {
        // The `otlp-traces-obfuscation-features` case expects 23 spans in 23 traces from the core agent. ADP folds the two
        // spans of `feat.rare.status` into one, so the case allows one fewer of each.
        let spans = spans();

        let traces: HashSet<Vec<u8>> = spans.iter().map(|(_, span)| span.trace_id.clone()).collect();
        assert_eq!(traces.len(), 23);
        assert_eq!(spans.len(), 23);
        let per_service: BTreeMap<&str, usize> = SERVICES
            .iter()
            .map(|service| (*service, spans.iter().filter(|(name, _)| name == service).count()))
            .collect();
        assert_eq!(
            per_service,
            BTreeMap::from([
                (BIG_SERVICE, 1),
                (CACHE_SERVICE, 3),
                (CARD_SERVICE, 3),
                (COMPONENT_SERVICE, 1),
                (HTTP_SERVICE, 4),
                (JSON_SERVICE, 2),
                (RARE_SERVICE, 4),
                (SQL_SERVICE, 4),
                (STACK_SERVICE, 1),
            ])
        );
    }

    #[test]
    fn every_name_is_unique_but_the_two_status_spans() {
        let mut names: BTreeMap<String, usize> = BTreeMap::new();
        for (_, span) in spans() {
            assert!(span.name.starts_with("feat."), "{}", span.name);
            *names.entry(span.name).or_default() += 1;
        }

        let repeated: Vec<(&str, usize)> = names
            .iter()
            .filter(|(_, count)| **count > 1)
            .map(|(name, count)| (name.as_str(), *count))
            .collect();
        assert_eq!(repeated, [("feat.rare.status", 2)]);
    }

    #[test]
    fn each_span_names_its_operation_after_itself_and_is_the_root_of_its_trace() {
        for (_, span) in spans() {
            assert_eq!(string_attribute(&span, "operation.name"), Some(span.name.clone()));
            assert!(span.parent_span_id.is_empty(), "{}", span.name);
        }
    }

    #[test]
    fn every_seed_has_the_decision_that_its_probe_needs() {
        let probes = obfuscation_features_probes();
        assert_eq!(probes.seeds.len(), probes.traces.len());
        assert_eq!(probes.seeds.len(), probes.decisions.len());
        for (seed, (rate, keeps)) in probes.seeds.iter().zip(&probes.decisions) {
            assert_eq!(
                super::super::sample_by_rate(u64::from(*seed), *rate),
                *keeps,
                "seed {seed:#x} at {rate}"
            );
        }

        let distinct: HashSet<u32> = probes.seeds.iter().copied().collect();
        assert_eq!(distinct.len(), probes.seeds.len(), "two traces share a seed");
    }

    #[test]
    fn only_the_three_rare_probes_are_in_the_drop_range() {
        let probes = obfuscation_features_probes();
        let spans = spans();
        let dropped: Vec<String> = probes
            .seeds
            .iter()
            .zip(&probes.decisions)
            .filter(|(_, (_, keeps))| !*keeps)
            .map(|(seed, _)| {
                let trace_id = super::super::trace_id(*seed);
                spans
                    .iter()
                    .find(|(_, span)| span.trace_id == trace_id)
                    .map(|(_, span)| span.name.clone())
                    .unwrap()
            })
            .collect();

        assert_eq!(dropped, ["feat.rare.drop", "feat.rare.status", "feat.rare.status"]);
    }

    #[test]
    fn the_two_status_spans_differ_in_the_status_code_only() {
        let statuses: Vec<Span> = spans()
            .into_iter()
            .filter(|(_, span)| span.name == "feat.rare.status")
            .map(|(_, span)| span)
            .collect();

        assert_eq!(statuses.len(), 2);
        let codes: Vec<Option<String>> = statuses
            .iter()
            .map(|span| string_attribute(span, "http.response.status_code"))
            .collect();
        assert_eq!(codes, [Some("200".to_string()), Some("404".to_string())]);
        // Without the code, the attributes and the status are the same, and no span has an error status.
        let without_code = |span: &Span| {
            span.attributes
                .iter()
                .filter(|attribute| attribute.key != "http.response.status_code")
                .cloned()
                .collect::<Vec<_>>()
        };
        assert_eq!(without_code(&statuses[0]), without_code(&statuses[1]));
        assert!(statuses.iter().all(|span| span.status.is_none()));
        assert!(statuses.iter().all(|span| span.kind == SpanKind::Server as i32));
        assert_ne!(statuses[0].trace_id, statuses[1].trace_id);
    }

    #[test]
    fn the_sql_probes_carry_the_queries_of_the_agent_tests() {
        for (name, statement) in [
            ("feat.sql.alias", "SELECT username AS person FROM users WHERE id=4"),
            (
                "feat.sql.digits",
                "SELECT host, status FROM ec2_status WHERE org_id = 42",
            ),
            (
                "feat.sql.dollar",
                "SELECT $func$INSERT INTO table VALUES ('a', 1, 2)$func$ FROM users",
            ),
            ("feat.sql.tables", "select * from users where id = 42"),
        ] {
            let span = span_named(name);
            assert_eq!(
                string_attribute(&span, "db.statement").as_deref(),
                Some(statement),
                "{name}"
            );
            assert_eq!(
                string_attribute(&span, "db.system").as_deref(),
                Some("postgresql"),
                "{name}"
            );
        }
    }

    #[test]
    fn the_url_probes_hold_a_percent_escape_and_its_decoded_control() {
        assert_eq!(
            string_attribute(&span_named("feat.http.escaped"), "url.full").as_deref(),
            Some("https://example.com/feat/a%41b/items")
        );
        assert_eq!(
            string_attribute(&span_named("feat.http.plain"), "url.full").as_deref(),
            Some("https://example.com/feat/aAb/items")
        );
    }

    #[test]
    fn the_cache_and_document_probes_carry_the_values_that_they_scrub() {
        assert_eq!(
            string_attribute(&span_named("feat.cache.redis"), "redis.raw_command").as_deref(),
            Some("SET key value")
        );
        assert_eq!(
            string_attribute(&span_named("feat.cache.valkey"), "valkey.raw_command").as_deref(),
            Some("SET key value")
        );
        assert_eq!(
            string_attribute(&span_named("feat.cache.valkey"), "span.type").as_deref(),
            Some("valkey")
        );
        assert_eq!(
            string_attribute(&span_named("feat.cache.memcached"), "memcached.command").as_deref(),
            Some("set mykey 0 60 5\r\nvalue")
        );
        assert_eq!(
            string_attribute(&span_named("feat.json.mongodb"), "mongodb.query").as_deref(),
            Some(JSON_BODY)
        );
        assert_eq!(
            string_attribute(&span_named("feat.json.elasticsearch"), "elasticsearch.body").as_deref(),
            Some(JSON_BODY)
        );
    }

    #[test]
    fn the_card_probes_differ_in_the_sum_and_the_key() {
        let value = |name: &str, key: &str| string_attribute(&span_named(name), key);

        assert_eq!(
            value("feat.card.valid", "payment.card").as_deref(),
            Some("4111111111111111")
        );
        assert_eq!(
            value("feat.card.invalid", "payment.card").as_deref(),
            Some("4111111111111112")
        );
        assert_eq!(
            value("feat.card.kept", "payment.kept").as_deref(),
            Some("4111111111111111")
        );
        assert_eq!(value("feat.card.kept", "payment.card"), None);
    }

    #[test]
    fn the_stack_component_and_big_probes_carry_their_attributes() {
        assert!(string_attribute(&span_named("feat.stack.trace"), "error.stack")
            .unwrap()
            .contains("probe.js"));
        assert_eq!(
            string_attribute(&span_named("feat.component"), "component").as_deref(),
            Some("probe-http-lib")
        );
        let resource = string_attribute(&span_named("feat.big"), "resource.name").unwrap();
        assert_eq!(resource.len(), BIG_RESOURCE_BYTES);
        assert!(resource.len() > 5000 && resource.len() < 15000);
    }
}
