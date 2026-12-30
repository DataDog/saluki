//! The check of metric origins, which a `compare` step turns on with `origins`.
//!
//! The check is separate from the comparison of the sides. One series can legitimately arrive with several origins, for
//! example when only some of its samples have a timestamp. So a comparison that needs one origin for each series would
//! fail for a case that isn't about origins.

use std::collections::BTreeSet;

use saluki_error::GenericError;
use serde::Deserialize;
use stele::{Metric, MetricOrigin};

use super::{failure, is_internal_telemetry_name};

/// The origins that the metrics of one name must have.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpectedOrigins {
    /// The exact name of the metrics.
    name: String,

    /// Every origin that the metrics have, in any order. On each side, the metrics must have each of these origins, and
    /// no other.
    expected: Vec<MetricOrigin>,
}

/// Checks that each entry can be met, and that no two entries have one name.
///
/// # Errors
///
/// If an entry expects no origin, if it has the name of an earlier entry, or if it has a name that the internal-name
/// filter removes, an error is returned.
pub fn validate(entries: &[ExpectedOrigins]) -> Result<(), String> {
    let mut names = BTreeSet::new();
    for ExpectedOrigins { name, expected } in entries {
        if expected.is_empty() {
            return Err(format!("the 'origins' entry of '{}' expects no origin", name));
        }
        if is_internal_telemetry_name(name) {
            return Err(format!(
                "'origins' names '{}', which a side sends about itself, so 'compare' leaves it out",
                name
            ));
        }
        if !names.insert(name) {
            return Err(format!(
                "'origins' has more than one entry for '{}': list every origin in one entry",
                name
            ));
        }
    }
    Ok(())
}

/// Checks the origins of the collected metrics of both sides.
///
/// Returns a failure with one line for each entry that a side doesn't meet.
pub fn check(
    entries: &[ExpectedOrigins], baseline: &[Metric], comparison: &[Metric],
) -> Option<(GenericError, Vec<String>)> {
    let mut unmet = Vec::new();
    for ExpectedOrigins { name, expected } in entries {
        let expected = expected.iter().copied().map(Some).collect::<BTreeSet<_>>();
        for (side, metrics) in [("baseline", baseline), ("comparison", comparison)] {
            let held = metrics
                .iter()
                .filter(|metric| metric.context().name() == name)
                .map(Metric::origin)
                .collect::<BTreeSet<_>>();
            if held.is_empty() {
                unmet.push(format!("The {} holds no metric named `{}`.", side, name));
            } else if held != expected {
                unmet.push(format!(
                    "The {} holds `{}` with the origins [{}], but `origins` expects [{}].",
                    side,
                    name,
                    describe(&held),
                    describe(&expected)
                ));
            }
        }
    }
    failure(unmet, "expected origin(s) not met.")
}

fn describe(origins: &BTreeSet<Option<MetricOrigin>>) -> String {
    origins
        .iter()
        .map(|origin| origin.map_or_else(|| "none".to_string(), |origin| origin.to_string()))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::{MetricsAnalyzer, MetricsOptions};
    use crate::steps::intake::CollectedData;

    const HOST_METRICS: Option<[u32; 3]> = Some([19, 0, 224]);
    const REDIS: Option<[u32; 3]> = Some([19, 0, 240]);

    /// Gauges of value 1, each with its name and its origin.
    fn data(metrics: &[(&str, Option<[u32; 3]>)]) -> CollectedData {
        let metrics = metrics
            .iter()
            .map(|(name, origin)| {
                let origin = origin.map(|[product, category, service]| {
                    json!({"product": product, "category": category, "service": service})
                });
                serde_json::from_value(json!({
                    "context": {"name": name, "tags": []},
                    "values": [[10, {"mtype": "Gauge", "value": 1.0}]],
                    "origin": origin,
                }))
                .expect("metric should deserialize")
            })
            .collect();
        CollectedData::with_metrics(metrics)
    }

    fn options(origins: &str) -> MetricsOptions {
        serde_saphyr::from_str(&format!("{{min_series: 1, origins: [{}]}}", origins)).expect("options should parse")
    }

    /// Runs the whole metrics analysis, and returns the details of its failure.
    fn analyze(
        baseline: &[(&str, Option<[u32; 3]>)], comparison: &[(&str, Option<[u32; 3]>)], origins: &str,
    ) -> Result<(), Vec<String>> {
        let options = options(origins);
        options.validate().expect("options should be valid");
        MetricsAnalyzer::new(&data(baseline), &data(comparison), Some(options))
            .expect("metrics should normalize")
            .run_analysis()
            .map_err(|(_, details)| details)
    }

    #[test]
    fn each_side_must_hold_exactly_the_expected_origins() {
        const ONE: &str = "{name: a, expected: [{product: 19, category: 0, service: 224}]}";
        const TWO: &str = "{name: a, expected: [{product: 19, category: 0, service: 240}, \
                           {product: 19, category: 0, service: 224}]}";
        let one = [("a", HOST_METRICS)];
        let two = [("a", HOST_METRICS), ("a", REDIS)];

        assert_eq!(analyze(&one, &one, ONE), Ok(()));
        assert_eq!(analyze(&two, &two, TWO), Ok(()));

        let expects_one = "but `origins` expects [{product: 19, category: 0, service: 224}].";
        for (comparison, held) in [
            (&[("a", None)][..], "none"),
            (&[("a", REDIS)], "{product: 19, category: 0, service: 240}"),
            (
                &[("a", HOST_METRICS), ("a", None)],
                "none, {product: 19, category: 0, service: 224}",
            ),
        ] {
            let line = format!("holds `a` with the origins [{}], {}", held, expects_one);
            let details = analyze(&one, comparison, ONE).unwrap_err();
            assert!(details.contains(&format!("The comparison {}", line)), "{:?}", details);

            // Two sides that agree on a wrong origin both fail.
            let details = analyze(comparison, comparison, ONE).unwrap_err();
            assert_eq!(
                details,
                [format!("The baseline {}", line), format!("The comparison {}", line)]
            );
        }

        let details = analyze(&two, &[("a", REDIS), ("a", REDIS)], TWO).unwrap_err();
        assert_eq!(details.len(), 1, "{:?}", details);
        assert!(details[0]
            .starts_with("The comparison holds `a` with the origins [{product: 19, category: 0, service: 240}]"));
    }

    #[test]
    fn an_expected_name_that_a_side_does_not_hold_fails() {
        let side = [("b", HOST_METRICS)];

        let details = analyze(
            &side,
            &side,
            "{name: a, expected: [{product: 19, category: 0, service: 224}]}",
        )
        .unwrap_err();

        assert_eq!(
            details,
            [
                "The baseline holds no metric named `a`.",
                "The comparison holds no metric named `a`."
            ]
        );
    }

    // One series arrives with two origins on the baseline, and with another origin or none on the comparison. The
    // comparison of the sides ignores origins, so a case that lists no origin for the name passes.
    #[test]
    fn origins_that_no_entry_names_are_not_checked() {
        let baseline = [("a", HOST_METRICS), ("a", Some([10, 10, 0])), ("b", HOST_METRICS)];
        let comparison = [("a", REDIS), ("a", None), ("b", HOST_METRICS)];

        assert_eq!(analyze(&baseline, &comparison, ""), Ok(()));
        assert_eq!(
            analyze(
                &baseline,
                &comparison,
                "{name: b, expected: [{product: 19, category: 0, service: 224}]}"
            ),
            Ok(())
        );
    }

    #[test]
    fn an_entry_needs_an_origin_and_its_own_name_outside_the_internal_names() {
        const ORIGIN: &str = "expected: [{product: 19, category: 0, service: 224}]";
        for (entries, expected) in [
            ("{name: a, expected: []}".to_string(), "the 'origins' entry of 'a' expects no origin"),
            (
                format!("{{name: a, {ORIGIN}}}, {{name: a, {ORIGIN}}}"),
                "'origins' has more than one entry for 'a': list every origin in one entry",
            ),
            (
                format!("{{name: datadog.agent.otlp.metrics, {ORIGIN}}}"),
                "'origins' names 'datadog.agent.otlp.metrics', which a side sends about itself, so 'compare' leaves it out",
            ),
        ] {
            assert_eq!(options(&entries).validate(), Err(expected.to_string()));
        }
    }
}
