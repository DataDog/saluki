//! YAML parsing for configuration files.

use serde::de::{DeserializeOwned, DeserializeSeed};

/// Deserializes a YAML document using YAML 1.1 scalar resolution.
///
/// Configuration files are commonly written against YAML 1.1 parsers, so plain scalars resolve the way those parsers
/// resolve them rather than by the stricter YAML 1.2 core schema:
///
/// - `yes`/`no`, `on`/`off`, and `y`/`n` (in any case) are booleans.
/// - Integers with a leading zero, such as `012`, are octal.
/// - `<<` merge keys are expanded.
///
/// Non-finite floats (`.inf`, `.nan`) in untyped positions are kept as their string spelling rather than rejecting
/// the whole document, leaving it to the consumer of that value to decide whether it's valid.
///
/// The default limits on the number of parsed nodes and events are lifted, as configuration files can legitimately
/// hold very large lists. Nesting depth, alias expansion, and total scalar size are still bounded.
///
/// Errors report only a message and location, never the surrounding source lines, as configuration files can hold
/// credentials. Comments are not retained, so runs of comments don't count against the comment limits.
///
/// # Errors
///
/// If the document isn't valid YAML, or doesn't deserialize as `T`, an error is returned.
pub fn from_str<T>(input: &str) -> Result<T, serde_saphyr::Error>
where
    T: DeserializeOwned,
{
    serde_saphyr::from_str_with_options(input, options())
}

/// Deserializes a YAML document with `seed`, parsing it as [`from_str`] does.
///
/// # Errors
///
/// If the document isn't valid YAML, or `seed` fails to deserialize it, an error is returned.
pub fn from_str_seed<'de, S>(input: &'de str, seed: S) -> Result<S::Value, serde_saphyr::Error>
where
    S: DeserializeSeed<'de>,
{
    serde_saphyr::with_deserializer_from_str_with_options(input, options(), |deserializer| {
        seed.deserialize(deserializer)
    })
}

/// Returns the parser options used by [`from_str`] and [`from_str_seed`].
///
/// Callers can adjust these options while retaining the scalar rules, resource limits, and source-free errors.
pub fn options() -> serde_saphyr::Options {
    let mut budget = serde_saphyr::Budget::default();
    budget.max_nodes = usize::MAX;
    budget.max_events = usize::MAX;

    serde_saphyr::options! {
        budget: Some(budget),
        emit_comments: false,
        legacy_octal_numbers: true,
        non_finite_float_policy: serde_saphyr::NonFiniteFloatPolicy::AsString,
        with_snippet: false,
    }
}

#[cfg(test)]
mod tests {
    use std::marker::PhantomData;

    use serde_json::{json, Value};

    use super::*;

    #[test]
    fn resolves_plain_scalars_with_yaml_1_1_rules() {
        let value: Value = from_str(
            "yes: yes\noff: Off\nshort: n\noctal: 012\nhex: 0x1F\nnot_octal: 08\nquoted: '012'\nkeyword: \"on\"\n",
        )
        .unwrap();

        assert_eq!(
            value,
            json!({
                "yes": true,
                "off": false,
                "short": false,
                "octal": 10,
                "hex": 31,
                "not_octal": 8.0,
                "quoted": "012",
                "keyword": "on",
            })
        );
    }

    #[test]
    fn expands_merge_keys() {
        let value: Value = from_str("base: &base {a: 1, b: 2}\nderived:\n  <<: *base\n  b: 3\n").unwrap();

        assert_eq!(value["derived"], json!({"a": 1, "b": 3}));
    }

    #[test]
    fn keeps_non_finite_floats_as_strings() {
        let value: Value = from_str("a: .inf\nb: -.inf\nc: .nan\n").unwrap();

        assert_eq!(value, json!({"a": ".inf", "b": "-.inf", "c": ".nan"}));
    }

    #[test]
    fn parses_documents_with_very_large_lists() {
        let mut input = String::from("items:\n");
        for i in 0..300_000 {
            input.push_str(&format!("  - item_{i}\n"));
        }

        let value: Value = from_str(&input).unwrap();

        assert_eq!(value["items"].as_array().unwrap().len(), 300_000);
    }

    #[test]
    fn rejects_duplicate_keys() {
        for input in ["a: 1\na: 2\n", "a: {b: 1, b: 2}\n", "<<: {a: 1, a: 2}\n"] {
            assert!(from_str::<Value>(input).is_err(), "{input:?}");
        }
    }

    #[test]
    fn errors_do_not_include_source_lines() {
        let input = "api_key: 0123456789abcdef0123456789abcdef\nlog_level: [unclosed\n";

        let error = from_str::<Value>(input).unwrap_err().to_string();

        assert!(!error.contains("0123456789abcdef"), "error leaks source: {error}");
        assert!(error.contains("line 2"), "error lacks location: {error}");
    }

    #[test]
    fn a_seed_parses_documents_as_from_str_does() {
        let mut large_list = String::from("items:\n");
        for i in 0..300_000 {
            large_list.push_str(&format!("  - item_{i}\n"));
        }
        let inputs = [
            "yes: yes\noff: Off\nshort: n\noctal: 012\nhex: 0x1F\nnot_octal: 08\nquoted: '012'\nkeyword: \"on\"\n",
            "base: &base {a: 1, b: 2}\nderived:\n  <<: *base\n  b: 3\n",
            "a: .inf\nb: -.inf\nc: .nan\n",
            &large_list,
            "proxy: # optional\n# a comment\nlog_level: info\n",
            "",
            "a: 1\na: 2\n",
            "api_key: 0123456789abcdef0123456789abcdef\nlog_level: [unclosed\n",
            "--- a\n--- b\n",
        ];

        for input in inputs {
            let seeded = from_str_seed(input, PhantomData::<Value>).map_err(|e| e.to_string());
            let plain = from_str::<Value>(input).map_err(|e| e.to_string());
            assert_eq!(seeded, plain, "{input:?}");
        }
    }

    #[test]
    fn parses_long_runs_of_comments() {
        let mut input = String::from("proxy: # optional\n");
        for i in 0..100 {
            input.push_str(&format!("# documentation line {i}\n"));
        }
        input.push_str("log_level: info\n");

        let value: Value = from_str(&input).unwrap();

        assert_eq!(value, json!({"proxy": null, "log_level": "info"}));
    }
}
