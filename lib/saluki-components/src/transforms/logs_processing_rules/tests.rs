use std::collections::HashMap;

use metrics::Counter;
use saluki_core::{
    components::test_util::TestComponentDriver,
    data_model::{
        event::{log::Log, metric::Metric, Event},
        tags::{Tag, TagSet},
    },
};
use saluki_metrics::test::TestRecorder;
use serde_json::json;
use stringtheory::MetaString;

use super::*;

fn exclude(pattern: &str) -> LogsProcessingRule {
    LogsProcessingRule::ExcludeAtMatch {
        name: "exclude".to_string(),
        pattern: pattern.to_string(),
    }
}

fn include(pattern: &str) -> LogsProcessingRule {
    LogsProcessingRule::IncludeAtMatch {
        name: "include".to_string(),
        pattern: pattern.to_string(),
    }
}

fn mask(pattern: &str, placeholder: &str) -> LogsProcessingRule {
    LogsProcessingRule::MaskSequences {
        name: "mask".to_string(),
        pattern: pattern.to_string(),
        replace_placeholder: placeholder.to_string(),
    }
}

fn transform(rules: &[LogsProcessingRule]) -> LogsProcessingRules {
    LogsProcessingRules {
        rules: compile_rules(rules).expect("test rules should compile"),
        events_dropped: Counter::noop(),
    }
}

/// Applies `rules` to a log with the given message, returning its message afterwards, or `None` if a rule dropped it.
fn apply(rules: &[LogsProcessingRule], message: &str) -> Option<String> {
    let mut log = Log::new(message.to_string());
    transform(rules).process(&mut log).then(|| log.message().to_string())
}

/// A table of messages to process, and what the rules should leave of each, or `None` if they should drop it.
type Cases<'a> = &'a [(&'a str, Option<&'a str>)];

#[track_caller]
fn assert_cases(rules: &[LogsProcessingRule], cases: Cases<'_>) {
    for (message, expected) in cases {
        assert_eq!(
            apply(rules, message).as_deref(),
            *expected,
            "message {message:?} with rules {rules:?}"
        );
    }
}

// The cases in the `agent_*` tests are ported from the logs processor tests of the Datadog Agent (`exclusionTests`,
// `inclusionTests`, `exclusionInclusionTests`, and `masksTests` in `comp/logs-library/processor/processor_test.go`),
// at DataDog/datadog-agent@e0c8d8d93be.

#[test]
fn agent_exclusion_cases() {
    assert_cases(
        &[exclude("world")],
        &[("hello", Some("hello")), ("world", None), ("a brand new world", None)],
    );
    assert_cases(
        &[exclude("$world")],
        &[("a brand new world", Some("a brand new world"))],
    );
}

#[test]
fn agent_inclusion_cases() {
    assert_cases(
        &[include("world")],
        &[
            ("hello", None),
            ("world", Some("world")),
            ("a brand new world", Some("a brand new world")),
        ],
    );
    // In the ported test, this is a global rule followed by a rule of the log's source. Every include must match.
    assert_cases(&[include("world"), include("^world")], &[("a brand new world", None)]);
}

#[test]
fn agent_exclusion_with_inclusion_cases() {
    assert_cases(
        &[exclude("^bob"), include(".*@datadoghq.com$")],
        &[
            ("bob@datadoghq.com", None),
            ("bill@datadoghq.com", Some("bill@datadoghq.com")),
            ("bob@amail.com", None),
            ("bill@amail.com", None),
        ],
    );
}

#[test]
fn agent_mask_cases() {
    assert_cases(
        &[mask("world", "[masked_world]")],
        &[
            ("hello", Some("hello")),
            ("hello world!", Some("hello [masked_world]!")),
        ],
    );
    assert_cases(
        &[mask("User=\\w+@datadoghq.com", "[masked_user]")],
        &[(
            "new test launched by User=beats@datadoghq.com on localhost",
            Some("new test launched by [masked_user] on localhost"),
        )],
    );
    let credit_card = "(?:4[0-9]{12}(?:[0-9]{3})?|[25][1-7][0-9]{14}|6(?:011|5[0-9][0-9])[0-9]{12}|3[47][0-9]{13}|3(?:0[0-5]|[68][0-9])[0-9]{11}|(?:2131|1800|35\\d{3})\\d{11})";
    assert_cases(
        &[mask(credit_card, "[masked_credit_card]")],
        &[(
            "The credit card 4323124312341234 was used to buy some time",
            Some("The credit card [masked_credit_card] was used to buy some time"),
        )],
    );
    assert_cases(
        &[mask("([Dd]ata_?values=)\\S+", "${1}[masked_value]")],
        &[
            (
                "New data added to Datavalues=123456 on prod",
                Some("New data added to Datavalues=[masked_value] on prod"),
            ),
            (
                "New data added to data_values=123456 on prod",
                Some("New data added to data_values=[masked_value] on prod"),
            ),
            (
                "New data added to data_values= on prod",
                Some("New data added to data_values= on prod"),
            ),
        ],
    );
}

#[test]
fn rules_apply_in_order_to_the_content_left_by_earlier_rules() {
    // A mask changes what later rules match.
    assert_cases(
        &[mask("secret", "[redacted]"), include("redacted")],
        &[("a secret", Some("a [redacted]")), ("nothing", None)],
    );
    assert_cases(
        &[mask("secret", "[redacted]"), include("secret")],
        &[("a secret", None)],
    );
    assert_cases(
        &[mask("[0-9]+", "NUM"), exclude("NUM")],
        &[("id 42", None), ("id x", Some("id x"))],
    );
    // Rules before a mask see the content before it.
    assert_cases(
        &[include("secret"), mask("secret", "[redacted]")],
        &[("a secret", Some("a [redacted]")), ("nothing", None)],
    );
    // Every include must match.
    assert_cases(
        &[include("a"), include("b")],
        &[("a", None), ("b", None), ("ab", Some("ab"))],
    );
    // A mask sees the placeholders of the masks before it.
    assert_cases(&[mask("a", "b"), mask("b", "c")], &[("ab", Some("cc"))]);
}

#[test]
fn masks_replace_every_match() {
    assert_cases(&[mask("x[0-9]", "X")], &[("x1 x2 y3 x4", Some("X X y3 X"))]);
    assert_cases(&[mask("secret", "")], &[("a secret b", Some("a  b"))]);
    assert_cases(&[mask("secret", "***")], &[("café secret ☕", Some("café *** ☕"))]);
}

#[test]
fn empty_content_and_empty_matches_behave_like_the_agent() {
    // These match the output of Go's `Regexp.ReplaceAll`.
    assert_cases(&[exclude("^$")], &[("", None), ("a", Some("a"))]);
    assert_cases(&[mask("x*", "M")], &[("", Some("M"))]);
    assert_cases(&[mask("b*", "-")], &[("abc", Some("-a-c-"))]);
    assert_cases(&[mask("", "-")], &[("abc", Some("-a-b-c-"))]);
}

#[test]
fn placeholder_expansion() {
    // Expected outputs match Go's `regexp.Regexp.ReplaceAll` expansion semantics.
    struct Case {
        pattern: &'static str,
        placeholder: &'static str,
        input: &'static str,
        expected: &'static str,
    }
    let cases = [
        Case {
            pattern: "(a)",
            placeholder: "[$01]",
            input: "a",
            expected: "[]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[${01}]",
            input: "a",
            expected: "[]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[${}]",
            input: "a",
            expected: "[${}]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[${ 1}]",
            input: "a",
            expected: "[${ 1}]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[$é]",
            input: "a",
            expected: "[]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[$$1]",
            input: "a",
            expected: "[$1]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[$]",
            input: "a",
            expected: "[$]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[$-]",
            input: "a",
            expected: "[$-]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[${1]",
            input: "a",
            expected: "[${1]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[$1x]",
            input: "a",
            expected: "[]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[${1}x]",
            input: "a",
            expected: "[ax]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[$0|${0}]",
            input: "a",
            expected: "[a|a]",
        },
        Case {
            pattern: "(a)",
            placeholder: "[$10]",
            input: "a",
            expected: "[]",
        },
        Case {
            pattern: "(a)(b)?",
            placeholder: "[$2]",
            input: "a",
            expected: "[]",
        },
        Case {
            pattern: "(?P<n>a)",
            placeholder: "[${n}|$n]",
            input: "a",
            expected: "[a|a]",
        },
        Case {
            pattern: "(?<n>a)",
            placeholder: "[${n}|$n]",
            input: "a",
            expected: "[a|a]",
        },
        Case {
            pattern: "(a)",
            placeholder: "$1²",
            input: "a",
            expected: "a²",
        },
    ];

    for case in cases {
        assert_eq!(
            apply(&[mask(case.pattern, case.placeholder)], case.input).as_deref(),
            Some(case.expected),
            "placeholder {:?} for pattern {:?}",
            case.placeholder,
            case.pattern,
        );
    }
}

#[test]
fn go_dialect_customer_categories_match_go_semantics() {
    // 1. ASCII shorthands (\w, \d, \s, \b) with (?i) folding and \s excluding \x0b.
    assert_cases(
        &[mask(r"\d+", "N")],
        &[("id=123 \u{0661}\u{0662}", Some("id=N \u{0661}\u{0662}"))],
    );
    assert_cases(&[mask(r"\s+", "_")], &[("a \t\x0b\u{00a0}b", Some("a_\x0b\u{00a0}b"))]);
    assert_cases(
        &[exclude(r"(?i)\W")],
        &[("abc\u{212a}\u{017f}", Some("abc\u{212a}\u{017f}")), ("café", None)],
    );
    assert_cases(&[exclude(r"\b中")], &[("中", Some("中"))]);

    // 2. Literal '[' inside character classes.
    assert_cases(&[include(r"[[]")], &[("[tag] msg", Some("[tag] msg")), ("msg", None)]);
    assert_cases(&[mask(r"[^[]+", "X")], &[("[abc", Some("[X"))]);

    // 3. Literal '-' adjacent to \w / \d inside character classes.
    assert_cases(&[mask(r"[\w-\.]+", "X")], &[("foo-bar.baz!", Some("X!"))]);
    assert_cases(&[mask(r"[\d-a]+", "X")], &[("0-a b", Some("X b"))]);

    // 4. Literal '{' not starting a Go counted repetition.
    assert_cases(&[include(r"^{")], &[("{\"k\":1}", Some("{\"k\":1}")), ("plain", None)]);

    // 5. \Q...\E quoting and unterminated \Q.
    assert_cases(
        &[mask(r"\Q[\w]{...}\E", "LIT")],
        &[(r"prefix [\w]{...} suffix", Some("prefix LIT suffix"))],
    );
    assert_cases(
        &[exclude(r"\Qend[")],
        &[("tail end[", None), ("tail end", Some("tail end"))],
    );

    // 6. Octal escapes (\0, \033).
    assert_cases(&[mask(r"[\0]+", "")], &[("a\0\0b", Some("ab"))]);
    assert_cases(
        &[mask(r"\033\[3[0-9]m", "")],
        &[("\x1b[31mERROR\x1b[0m", Some("ERROR\x1b[0m"))],
    );

    // 7. Escaped \< and \>.
    assert_cases(
        &[exclude(r"\<ERROR\>")],
        &[("level <ERROR>", None), ("level ERROR", Some("level ERROR"))],
    );
}

#[test]
fn supports_advanced_go_dialect_rules() {
    assert_cases(
        &[mask("(?P<x>hi)|(?P<x>bye)", "[$x]")],
        &[("hi and bye", Some("[hi] and [bye]"))],
    );
    assert_cases(&[mask("a(?P<1W>x*)b", "$1W")], &[("-ab-axxb-", Some("--xx-"))]);
    assert_cases(&[mask("(a)(b){0}(c)", ".$1|$3.")], &[("xacx", Some("x.a|c.x"))]);
    assert_cases(&[exclude(r"\x{D800}")], &[("plain text", Some("plain text"))]);
    assert_cases(
        &[exclude(r"a\Q\E+"), exclude("b(?i)+c")],
        &[("aaa", None), ("bbbC", None), ("ok", Some("ok"))],
    );
    assert_cases(
        &[mask("a+(?i)?b", "MASK")],
        &[("b", Some("MASK")), ("B", Some("MASK")), ("aaB", Some("MASK"))],
    );
    assert_cases(
        &[mask(r"a+\Q\E?b", "MASK")],
        &[("b", Some("MASK")), ("aab", Some("MASK"))],
    );
    assert_cases(
        &[mask("a+?(?i)?b", "MASK")],
        &[("b", Some("MASK")), ("aaB", Some("MASK"))],
    );
    assert_cases(
        &[mask("a+(?i)*b", "MASK")],
        &[("b", Some("MASK")), ("aaB", Some("MASK"))],
    );
}

#[test]
fn rejects_rust_only_and_invalid_go_patterns() {
    for pattern in [r"(?x)a", r"(?R)a", r"(?u)a", r"\1", r"\Q\E*", "(?i)*", "(", "a{1001}"] {
        let rules = vec![exclude(pattern)];
        assert!(
            compile_rules(&rules).is_err(),
            "pattern {pattern:?} must fail to compile"
        );
    }
}

#[test]
fn a_mask_changes_only_the_message() {
    let mut log = Log::new("user=alice logged in")
        .with_status("warn")
        .with_source(Some(MetaString::from("app")))
        .with_hostname(Some(MetaString::from("host-1")))
        .with_service(Some(MetaString::from("auth")))
        .with_tags(Some(TagSet::from_iter([Tag::from("env:prod")])))
        .with_additional_properties(Some(HashMap::from([(MetaString::from("user"), json!("alice"))])));
    let mut expected = log.clone();
    expected.set_message("user=[masked] logged in");

    assert!(transform(&[mask("user=\\w+", "user=[masked]")]).process(&mut log));
    assert_eq!(log, expected);
}

#[test]
fn an_unchanged_message_isnt_replaced() {
    // Long enough that the message is stored on the heap, so a replacement would move it.
    let message = "a message that isn't masked, long enough to be stored on the heap";
    for rules in [
        vec![mask("secret", "x")],
        vec![mask("masked", "masked")],
        vec![include("message")],
    ] {
        let mut log = Log::new(message.to_string());
        let original = log.message().as_ptr();

        assert!(transform(&rules).process(&mut log));
        assert_eq!(log.message(), message);
        assert_eq!(
            log.message().as_ptr(),
            original,
            "rules {rules:?} should keep the original message"
        );
    }
}

fn describe(event: Event) -> String {
    match event {
        Event::Log(log) => format!("log:{}", log.message()),
        Event::Metric(metric) => format!("metric:{}", metric.context().name()),
        other => panic!("unexpected event: {other:?}"),
    }
}

/// Runs the transform with `rules` over `events`, returning what it outputs and the logs it counted as dropped.
async fn run(rules: Vec<LogsProcessingRule>, events: Vec<Event>) -> (Vec<String>, Option<u64>) {
    let recorder = TestRecorder::default();
    let _local = metrics::set_default_local_recorder(&recorder);

    let (control, mut output) =
        TestComponentDriver::synchronous_transform(LogsProcessingRulesConfiguration::new(rules))
            .await
            .expect("transform should build");
    control.send_events(events).await;
    control.shutdown().await.expect("transform should stop cleanly");

    let described = output.collect().await.into_iter().flatten().map(describe).collect();
    let dropped = recorder.counter((
        "component_events_dropped_total",
        &[
            ("component_id", "test"),
            ("component_type", "transform"),
            ("intentional", "true"),
            ("drop_reason", "processing_rule"),
        ][..],
    ));
    (described, dropped)
}

#[tokio::test]
async fn dropped_logs_are_counted_and_the_rest_keep_their_order() {
    let events = vec![
        Event::Log(Log::new("keep 1")),
        Event::Log(Log::new("drop 1")),
        Event::Log(Log::new("drop 2")),
        Event::Metric(Metric::counter("drop", 1.0)),
        Event::Log(Log::new("keep 2 secret")),
        Event::Log(Log::new("keep 3")),
        Event::Log(Log::new("drop 3")),
    ];

    let (output, dropped) = run(vec![exclude("drop"), mask("secret", "***")], events).await;

    assert_eq!(output, ["log:keep 1", "metric:drop", "log:keep 2 ***", "log:keep 3"]);
    assert_eq!(dropped, Some(3));
}

#[tokio::test]
async fn every_log_can_be_dropped() {
    let events = vec![Event::Log(Log::new("a")), Event::Log(Log::new("b"))];

    let (output, dropped) = run(vec![include("never")], events).await;

    assert!(output.is_empty(), "unexpected output: {output:?}");
    assert_eq!(dropped, Some(2));
}

#[tokio::test]
async fn no_rules_keep_every_log() {
    let events = vec![Event::Log(Log::new("a")), Event::Log(Log::new("b"))];

    let (output, dropped) = run(Vec::new(), events).await;

    assert_eq!(output, ["log:a", "log:b"]);
    assert_eq!(dropped.unwrap_or_default(), 0);
}

#[tokio::test]
async fn an_invalid_pattern_fails_the_build_naming_the_rule() {
    let rules = vec![LogsProcessingRule::MaskSequences {
        name: "bad_mask".to_string(),
        pattern: "(".to_string(),
        replace_placeholder: "x".to_string(),
    }];

    let error = match TestComponentDriver::synchronous_transform(LogsProcessingRulesConfiguration::new(rules)).await {
        Ok(_) => panic!("an invalid pattern should fail the build"),
        Err(error) => format!("{error:#}"),
    };

    assert!(
        error.contains("Invalid pattern '(' for logs processing rule 'bad_mask'"),
        "unexpected error: {error}"
    );
}

#[tokio::test]
async fn byte_splitting_re2_mask_fails_closed_and_drops_log() {
    // RE2 accepts \C (match single byte). On multibyte UTF-8 ("é"), ^\C produces a non-char-boundary offset [0, 1).
    // Masking must fail closed by dropping the affected log and incrementing events_dropped rather than panicking or
    // forwarding unredacted text.
    let events = vec![Event::Log(Log::new("é")), Event::Log(Log::new("ascii"))];

    let (output, dropped) = run(vec![mask(r"^\C", "X")], events.clone()).await;
    assert_eq!(output, ["log:Xscii"]);
    assert_eq!(dropped, Some(1));

    let (output_template, dropped_template) = run(vec![mask(r"^(\C)", "[$1]")], events).await;
    assert_eq!(output_template, ["log:[a]scii"]);
    assert_eq!(dropped_template, Some(1));
}
