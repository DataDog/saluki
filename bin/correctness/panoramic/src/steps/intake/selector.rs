//! Which series of the metrics requests that an intake recorded a step selects.
//!
//! A selector is a map. Each field that it holds must hold for a series, so a selector with no field selects every
//! series:
//!
//! - `name`: the series with this exact name, or with one of the names of a list.
//! - `name_prefix`: the series whose name starts with the prefix, or with one of the prefixes of a list.
//! - `name_regex`: the series whose name matches the regular expression anywhere. Write `^` and `$` to anchor it.
//! - `tags`: the series that hold each of these tags. Other tags are allowed.
//! - `sender`: the series of the requests from this sender, and of the requests that have no known `User-Agent`. A
//!   request with no known `User-Agent` cannot be ruled out, so it is selected too. Only the outer selector takes
//!   `sender`.
//! - `not`: the series that the selector in it does not select. With a list of selectors, the series that none of them
//!   selects.
//!
//! An exception for one name uses `name`, not `name_prefix`: as a prefix, `app.count` also selects `app.count_extra`.

use std::fmt::Write as _;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use stele::Metric;

use super::sender::Sender;

/// The fields of a selector, as a case writes them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    #[serde(default)]
    name: Option<OneOrMany>,
    #[serde(default)]
    name_prefix: Option<OneOrMany>,
    #[serde(default)]
    name_regex: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    sender: Option<Sender>,
    #[serde(default)]
    not: Option<Value>,
}

/// One string, or a list of strings.
#[derive(Deserialize)]
#[serde(untagged, expecting = "a string or a list of strings")]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    /// The strings, sorted and without repeats.
    ///
    /// # Errors
    ///
    /// Returns an error if the list is empty or holds an empty string. `field` names the field in the error.
    fn into_sorted(self, field: &str) -> Result<Vec<String>, String> {
        let mut values = match self {
            Self::One(value) => vec![value],
            Self::Many(values) => values,
        };
        if values.is_empty() {
            return Err(format!(
                "'{}' is an empty list: give a value, or leave the field out",
                field
            ));
        }
        if values.iter().any(String::is_empty) {
            return Err(format!(
                "'{}' holds an empty string: give a value, or leave the field out",
                field
            ));
        }
        values.sort();
        values.dedup();
        Ok(values)
    }
}

/// Selects series of metrics by their name, their tags and the sender of their request.
#[derive(Debug)]
pub(crate) struct MetricSelector {
    /// The exact names, sorted, or empty for any name.
    names: Vec<String>,
    /// The name prefixes, sorted, or empty for any name.
    prefixes: Vec<String>,
    /// The regular expression that the name matches, or `None` for any name.
    regex: Option<Regex>,
    /// The tags that the series holds, sorted.
    tags: Vec<String>,
    /// The sender of the request, or `None` for any sender.
    sender: Option<Sender>,
    /// The selectors that must not select the series.
    not: Vec<MetricSelector>,
}

impl MetricSelector {
    /// Reads the selector that a case writes as `value`.
    ///
    /// # Errors
    ///
    /// Returns an error if `value` is not a map of the fields of a selector, if a list is empty or holds an empty
    /// string, if `name_regex` is empty or does not compile, or if a selector in `not` holds `sender`.
    pub(crate) fn parse(value: Value) -> Result<Self, String> {
        Self::parse_at(value, true)
    }

    /// Reads the selector `value`, which is the outer selector if `outer` is true, or a selector in `not`.
    fn parse_at(value: Value, outer: bool) -> Result<Self, String> {
        let Some(fields) = value.as_object() else {
            return Err(format!("a metric selector is a map, not {}", value));
        };
        // Serde reads a field with no value as a field that the case leaves out, which widens the selector.
        if let Some((field, _)) = fields.iter().find(|(_, value)| value.is_null()) {
            return Err(format!(
                "'{}' has no value: give it a value, or leave the field out",
                field
            ));
        }
        let written: Written = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if written.sender.is_some() && !outer {
            return Err(
                "'sender' is an option of the outer selector only: a selector in 'not' selects series, and the sender \
                 belongs to the request"
                    .to_string(),
            );
        }
        let regex = match written.name_regex {
            None => None,
            Some(pattern) if pattern.is_empty() => {
                return Err("'name_regex' is empty, so it selects every series: leave it out instead".to_string())
            }
            Some(pattern) => Some(Regex::new(&pattern).map_err(|e| format!("'name_regex' does not compile: {}", e))?),
        };
        let tags = match written.tags {
            None => Vec::new(),
            Some(tags) => OneOrMany::Many(tags).into_sorted("tags")?,
        };
        let not = match written.not {
            None => Vec::new(),
            Some(Value::Array(selectors)) if selectors.is_empty() => {
                return Err("'not' is an empty list, so it rules out no series: leave it out instead".to_string())
            }
            Some(Value::Array(selectors)) => selectors
                .into_iter()
                .enumerate()
                .map(|(index, selector)| {
                    Self::parse_at(selector, false).map_err(|e| format!("in 'not[{}]': {}", index, e))
                })
                .collect::<Result<_, _>>()?,
            Some(selector) => vec![Self::parse_at(selector, false).map_err(|e| format!("in 'not': {}", e))?],
        };
        Ok(Self {
            names: written
                .name
                .map(|name| name.into_sorted("name"))
                .transpose()?
                .unwrap_or_default(),
            prefixes: written
                .name_prefix
                .map(|prefix| prefix.into_sorted("name_prefix"))
                .transpose()?
                .unwrap_or_default(),
            regex,
            tags,
            sender: written.sender,
            not,
        })
    }

    /// The sender that the selector names, or `None` if it selects the requests of every sender.
    pub(super) fn sender(&self) -> Option<Sender> {
        self.sender
    }

    /// Whether the selector names a sender.
    pub(crate) fn names_sender(&self) -> bool {
        self.sender.is_some()
    }

    /// Whether the selector narrows the series by name or by tag. A selector without `name`, `name_prefix`,
    /// `name_regex` or `tags` selects every series, except the ones that `not` excludes.
    pub(crate) fn narrows(&self) -> bool {
        !self.names.is_empty() || !self.prefixes.is_empty() || self.regex.is_some() || !self.tags.is_empty()
    }

    /// Whether the selector selects series of a request of `sender`. `None` is a request with no known `User-Agent`,
    /// which the selector cannot rule out.
    pub(super) fn selects_request(&self, sender: Option<Sender>) -> bool {
        match (self.sender, sender) {
            (None, _) | (Some(_), None) => true,
            (Some(expected), Some(sender)) => expected == sender,
        }
    }

    /// Whether the selector selects the series `metric`, whatever its request.
    pub(crate) fn selects(&self, metric: &Metric) -> bool {
        let name = metric.context().name();
        let tags = metric.context().tags();
        (self.names.is_empty() || self.names.binary_search_by(|n| n.as_str().cmp(name)).is_ok())
            && (self.prefixes.is_empty() || self.prefixes.iter().any(|prefix| name.starts_with(prefix.as_str())))
            && self.regex.as_ref().is_none_or(|regex| regex.is_match(name))
            && self.tags.iter().all(|tag| tags.contains(tag))
            && !self.not.iter().any(|not| not.selects(metric))
    }

    /// Describes the selected data points, such as `metric data points with a name that starts with 'app.'`. Two
    /// selectors that select the same series in the same way have the same description, whatever the order of their
    /// lists.
    pub(crate) fn describe(&self) -> String {
        let clauses = self.clauses();
        if clauses.is_empty() {
            "metric data points of every series".to_string()
        } else {
            format!("metric data points {}", clauses.join(" and "))
        }
    }

    /// The clauses of the description, one for each field.
    fn clauses(&self) -> Vec<String> {
        let mut clauses = Vec::new();
        match self.names.as_slice() {
            [] => {}
            [name] => clauses.push(format!("named '{}'", name)),
            names => clauses.push(format!("named one of {}", quoted(names))),
        }
        match self.prefixes.as_slice() {
            [] => {}
            [prefix] => clauses.push(format!("with a name that starts with '{}'", prefix)),
            prefixes => clauses.push(format!("with a name that starts with one of {}", quoted(prefixes))),
        }
        if let Some(regex) = &self.regex {
            clauses.push(format!("with a name that matches '{}'", regex.as_str()));
        }
        match self.tags.as_slice() {
            [] => {}
            [tag] => clauses.push(format!("with the tag '{}'", tag)),
            tags => clauses.push(format!("with the tags {}", quoted(tags))),
        }
        if let Some(sender) = self.sender {
            clauses.push(format!("from {} or from a request with no known sender", sender.name()));
        }
        if !self.not.is_empty() {
            let mut excepted: Vec<String> = self
                .not
                .iter()
                .map(|not| {
                    let clauses = not.clauses();
                    if clauses.is_empty() {
                        "of every series".to_string()
                    } else {
                        clauses.join(" and ")
                    }
                })
                .collect();
            excepted.sort();
            excepted.dedup();
            clauses.push(format!("except those {}", excepted.join(", or those ")));
        }
        clauses
    }

    /// A short label of the selector for a file name. A selector of one prefix alone is the prefix, and a selector with
    /// no field is `every-series`. Another label ends with a hash of the description, so two selectors that select
    /// different series have different labels.
    pub(crate) fn label(&self) -> String {
        if let ([prefix], [], None, [], None, []) = (
            self.prefixes.as_slice(),
            self.names.as_slice(),
            &self.regex,
            self.tags.as_slice(),
            self.sender,
            self.not.as_slice(),
        ) {
            return prefix.clone();
        }
        let mut label = String::new();
        if let Some(sender) = self.sender {
            let _ = write!(label, "{}-", sender.name());
        }
        for value in self.names.iter().chain(&self.prefixes) {
            let _ = write!(label, "{}-", value);
        }
        if let Some(regex) = &self.regex {
            let _ = write!(label, "{}-", regex.as_str());
        }
        for tag in &self.tags {
            let _ = write!(label, "{}-", tag);
        }
        if !self.not.is_empty() {
            label.push_str("not");
        }
        let label = label.trim_end_matches('-');
        if label.is_empty() {
            return "every-series".to_string();
        }
        // FNV-1a, which is stable across runs and builds, unlike the hasher of the standard library.
        let hash = self.describe().bytes().fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
        let short: String = label.chars().take(LABEL_CHARS).collect();
        format!("{}-{:08x}", short, hash)
    }
}

/// Most characters of a label before its hash, so that the label fits the 60 characters of a file name.
const LABEL_CHARS: usize = 48;

/// Quotes each of `values` and joins them with commas, such as `'a', 'b'`.
fn quoted(values: &[String]) -> String {
    values
        .iter()
        .map(|value| format!("'{}'", value))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steps::intake::fixtures::{gauge, metric};

    fn selector(yaml: &str) -> MetricSelector {
        MetricSelector::parse(serde_saphyr::from_str(yaml).unwrap()).unwrap()
    }

    fn rejected(yaml: &str) -> String {
        MetricSelector::parse(serde_saphyr::from_str(yaml).unwrap()).unwrap_err()
    }

    fn series(name: &str, tags: &[&str]) -> Metric {
        metric(name, tags, &[gauge(1.0)])
    }

    /// The names among `names` that `selector` selects, each as a series with the tag `env:test`.
    fn selected<'a>(selector: &MetricSelector, names: &[&'a str]) -> Vec<&'a str> {
        names
            .iter()
            .copied()
            .filter(|name| selector.selects(&series(name, &["env:test"])))
            .collect()
    }

    const NAMES: [&str; 6] = [
        "app.count",
        "app.count_extra",
        "app.rate",
        "datadog.agent.data_plane.running",
        "datadog.agent_data_plane.running",
        "datadog.dogstatsd.client.metrics",
    ];

    #[test]
    fn a_selector_without_fields_selects_every_series() {
        assert_eq!(selected(&selector("{}"), &NAMES), NAMES);
    }

    #[test]
    fn a_name_selects_that_name_only() {
        assert_eq!(selected(&selector("{name: app.count}"), &NAMES), ["app.count"]);
        assert_eq!(
            selected(&selector("{name: [app.rate, app.count]}"), &NAMES),
            ["app.count", "app.rate"]
        );
    }

    #[test]
    fn a_name_prefix_selects_every_name_that_starts_with_it() {
        assert_eq!(
            selected(&selector("{name_prefix: app.count}"), &NAMES),
            ["app.count", "app.count_extra"]
        );
        assert_eq!(
            selected(&selector("{name_prefix: [app.r, datadog.agent.]}"), &NAMES),
            ["app.rate", "datadog.agent.data_plane.running"]
        );
    }

    #[test]
    fn a_name_regex_matches_anywhere_unless_anchored() {
        assert_eq!(
            selected(&selector("{name_regex: 'data_plane'}"), &NAMES),
            ["datadog.agent.data_plane.running", "datadog.agent_data_plane.running"]
        );
        assert_eq!(
            selected(&selector(r"{name_regex: '^app\.(count|rate)$'}"), &NAMES),
            ["app.count", "app.rate"]
        );
    }

    #[test]
    fn tags_select_the_series_that_hold_each_of_them() {
        let both = selector("{tags: ['env:test', 'team:a']}");
        assert!(both.selects(&series("app.count", &["team:a", "env:test", "host:x"])));
        assert!(!both.selects(&series("app.count", &["env:test"])));
        assert!(selector("{tags: ['env:test']}").selects(&series("app.count", &["env:test", "env:test"])));
    }

    #[test]
    fn every_field_of_a_selector_must_hold() {
        let selector = selector("{name_prefix: app., name_regex: 'count', tags: ['env:test']}");
        assert_eq!(selected(&selector, &NAMES), ["app.count", "app.count_extra"]);
        assert!(!selector.selects(&series("app.count", &["env:prod"])));
    }

    #[test]
    fn not_rules_out_what_its_selector_selects_or_what_any_of_its_selectors_selects() {
        let strict = selector("{not: {name_prefix: datadog.agent.}}");
        assert_eq!(
            selected(&strict, &NAMES),
            [
                "app.count",
                "app.count_extra",
                "app.rate",
                "datadog.agent_data_plane.running",
                "datadog.dogstatsd.client.metrics"
            ]
        );
        let namespace = selector(
            "{name_prefix: datadog., not: [{name_prefix: [datadog.agent.]}, {name: [datadog.dogstatsd.client.metrics]}]}",
        );
        assert_eq!(selected(&namespace, &NAMES), ["datadog.agent_data_plane.running"]);
        // A name in `not` rules out that name only.
        let exact = selector("{name_prefix: app., not: {name: app.count}}");
        assert_eq!(selected(&exact, &NAMES), ["app.count_extra", "app.rate"]);
    }

    #[test]
    fn a_sender_selects_its_requests_and_the_requests_with_no_known_sender() {
        let adp = selector("{sender: adp}");
        assert!(adp.selects_request(Some(Sender::Adp)));
        assert!(adp.selects_request(None));
        assert!(!adp.selects_request(Some(Sender::Agent)));
        assert!(!adp.selects_request(Some(Sender::TraceAgent)));
        let any = selector("{}");
        assert!(any.selects_request(Some(Sender::Agent)));
        assert!(any.selects_request(None));
        assert_eq!(adp.sender(), Some(Sender::Adp));
        assert_eq!(any.sender(), None);
    }

    #[test]
    fn a_selector_that_cannot_be_honored_is_rejected() {
        let cases = [
            ("[a]", "a metric selector is a map"),
            ("{name: []}", "'name' is an empty list"),
            ("{name_prefix: ''}", "'name_prefix' holds an empty string"),
            ("{name_prefix: [a, '']}", "'name_prefix' holds an empty string"),
            ("{name: {a: 1}}", "a string or a list of strings"),
            ("{tags: []}", "'tags' is an empty list"),
            ("{name_regex: ''}", "'name_regex' is empty"),
            ("{name_regex: '('}", "'name_regex' does not compile"),
            ("{service: fx}", "unknown field `service`"),
            ("{sender: collector}", "unknown variant `collector`"),
            ("{not: []}", "'not' is an empty list"),
            (
                "{not: {sender: adp}}",
                "in 'not': 'sender' is an option of the outer selector only",
            ),
            (
                "{not: [{name: a}, {name_regex: '('}]}",
                "in 'not[1]': 'name_regex' does not compile",
            ),
            ("{not: {not: {nam: a}}}", "in 'not': in 'not': unknown field `nam`"),
            ("{name_prefix: }", "'name_prefix' has no value"),
            ("{name: ~}", "'name' has no value"),
            ("{tags: null}", "'tags' has no value"),
            ("{sender: ~}", "'sender' has no value"),
            ("{name_prefix: a, not: ~}", "'not' has no value"),
            ("{not: {name: ~}}", "in 'not': 'name' has no value"),
        ];
        for (yaml, error) in cases {
            let rejected = rejected(yaml);
            assert!(rejected.contains(error), "'{}' is not in: {}", error, rejected);
        }
    }

    #[test]
    fn the_description_names_each_field_and_ignores_the_order_of_lists() {
        assert_eq!(
            selector("{name_prefix: 'fx.'}").describe(),
            "metric data points with a name that starts with 'fx.'"
        );
        assert_eq!(selector("{}").describe(), "metric data points of every series");
        assert_eq!(
            selector("{sender: adp, name_prefix: datadog., not: [{name: [b, a]}, {name_prefix: datadog.agent.}]}")
                .describe(),
            selector("{name_prefix: [datadog.], sender: adp, not: [{name_prefix: datadog.agent.}, {name: [a, b, a]}]}")
                .describe(),
        );
        assert_eq!(
            selector(r"{sender: adp, name: [b, a], name_regex: '^x$', tags: [t:1], not: {name_prefix: [p, q]}}")
                .describe(),
            "metric data points named one of 'a', 'b' and with a name that matches '^x$' and with the tag 't:1' and \
             from adp or from a request with no known sender and except those with a name that starts with one of \
             'p', 'q'"
        );
    }

    #[test]
    fn the_label_of_one_prefix_is_the_prefix() {
        assert_eq!(selector("{name_prefix: 'fx.'}").label(), "fx.");
        assert!(selector("{sender: adp, name_prefix: datadog., not: {name: a}}")
            .label()
            .starts_with("adp-datadog.-not-"));
        assert_eq!(selector("{}").label(), "every-series");
    }

    #[test]
    fn selectors_that_select_different_series_have_different_labels() {
        for (a, b) in [
            ("{name: 'fx.'}", "{name_prefix: 'fx.', tags: ['a:b']}"),
            ("{name: 'fx.'}", "{name: 'fx.', tags: ['a:b']}"),
            (
                "{sender: adp, not: {name_prefix: datadog.agent.}}",
                "{sender: adp, not: {name: x}}",
            ),
        ] {
            assert_ne!(selector(a).label(), selector(b).label(), "{} and {}", a, b);
        }
        let long = format!("{{name: '{}', tags: ['a:b']}}", "x".repeat(100));
        assert!(selector(&long).label().len() <= 57);
    }
}
