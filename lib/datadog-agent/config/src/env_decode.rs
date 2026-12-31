//! Decode a raw environment-variable string into the JSON shape the schema declares for a leaf.
//!
//! The Datadog Agent turns an environment string into a typed value in one place
//! (`insertNodeFromString`): a registered per-key transformer when the schema names an
//! `env_parser`, otherwise a cast against the key's default type. This module ports both halves so
//! ADP can build a resolved view of real JSON arrays, objects, numbers, and booleans at each
//! nested path, which a single ordinary deserialization then reads.
//!
//! Supported splitting and delimiter behavior matches the Agent bug-for-bug (see the per-function notes).
//! Generic JSON decoding stays strict for Saluki-only callers. The Datadog environment reader applies the
//! Agent's collection fallbacks, and the named collection strategies model its per-key JSON transforms.
//! The Datadog environment reader keeps invalid boolean strings for the leaf deserializer's `false` fallback.
//!
//! The scalar type fallbacks are the string half of [`crate::cast_de`], which every configuration
//! source shares, so an environment variable and a file accept the same spellings for a leaf.
//!
//! One type is intentionally left as a string: a `Duration` leaf keeps its raw text and is parsed by
//! `crate::duration_de` at deserialize time, because a duration also arrives from the file (a Go
//! duration string) and from the Agent stream (integer nanoseconds), so that leaf must stay
//! shape-tolerant regardless of the environment.

use serde_json::{Map, Number, Value};
use tracing::warn;

use crate::cast_de;

/// How to decode a raw environment string into a JSON value for one leaf.
///
/// The named-parser variants mirror the schema's `env_parser`.
/// Type fallbacks mirror the Agent's casts against a leaf's default type.
/// Per-key collection variants preserve the Agent's JSON transform behavior.
/// Saluki-only variants have no Agent cast to match.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnvDecode {
    /// `env_parser: json`: parse the string as a JSON document.
    Json,
    /// `env_parser: comma_separated`: split on `,`, no trimming.
    CommaSeparated,
    /// `env_parser: comma_and_space_separated`: split on `,` or space, dropping empties.
    CommaAndSpaceSeparated,
    /// `env_parser: comma_then_space_separated`: split on `,` if present else space, trimmed.
    CommaThenSpaceSeparated,
    /// `env_parser: csv_comma_separated`: the first CSV record, with leading spaces trimmed and lazy quotes.
    CsvCommaSeparated,
    /// `env_parser: json_list_or_comma_separated`: a `[...]` JSON list, else split on `,`.
    JsonListOrCommaSeparated,
    /// `env_parser: json_list_or_space_separated`: a `[...]` JSON list, else split on space.
    JsonListOrSpaceSeparated,
    /// `env_parser: traces_span`: `svc|op=rate,...` into a `{name: rate}` object.
    TracesSpan,
    /// Type fallback: a plain string, taken verbatim.
    RawString,
    /// Type fallback: a boolean, parsed with Go's `strconv.ParseBool` grammar.
    Bool,
    /// Type fallback: a signed integer, in Go's `strconv.ParseInt` base-0 grammar (the Agent's `int`
    /// cast): optional sign, `0x`/`0o`/`0b` prefixes, a leading `0` as octal, and `_` separators.
    Integer,
    /// [`Self::Integer`] for a key with `saturate_integer`: an integer outside the `i64` range reads as
    /// `i64::MIN` or `i64::MAX`.
    SaturatingInteger,
    /// Type fallback: a finite floating-point number, in Go's `strconv.ParseFloat` grammar.
    Float,
    /// Type fallback: a string list (the Agent's `[]string` cast). A JSON array of strings or `null`
    /// is decoded as JSON; anything else is split on whitespace.
    StringList,
    /// Type fallback: a duration, carried through as a string for `crate::duration_de`.
    DurationString,
    /// Type fallback: a map/object (or any non-scalar), parsed as a JSON document.
    JsonValue,
    /// A JSON array, else the raw string.
    ///
    /// For a key with a list default whose consumer decodes a string itself. The Agent decodes the value
    /// of such a key only when it's a JSON array (`decodeJSONEnv`, `pkg/config/nodetreemodel/config.go`).
    /// It stores any other value, such as invalid JSON or a JSON object, as the string it is, and the
    /// consumer rejects that string only when the feature that uses the key runs.
    JsonArrayOrRawString,
    /// A JSON array, else an empty array.
    ///
    /// For a key with a list default and `env_parser: json` whose consumer decodes the value itself. The Agent decodes
    /// the value of such a key into a string list (`ParseEnvJSON`, `pkg/config/nodetreemodel/config.go`). When the
    /// value isn't a JSON array, it logs an error and reads the value as an empty list, which still replaces a value
    /// from the configuration file.
    JsonArrayOrEmpty,
    /// A JSON array of maps, else an empty array.
    ///
    /// The Agent's `ParseEnvJSON` retains a nil map for an array element that is not an object or `null`.
    /// Keep those elements as `null`, so the leaf deserializer can apply its map fallback.
    JsonMapArrayOrEmpty,
    /// A JSON object, else an empty object.
    ///
    /// For a key with a map default and `env_parser: json` whose consumer decodes the value itself. The Agent decodes
    /// the value of such a key into a map (`ParseEnvJSON`, `pkg/config/nodetreemodel/config.go`). When the value isn't
    /// a JSON object, it logs an error and reads the value as an empty map, which still replaces a value from the
    /// configuration file.
    JsonObjectOrEmpty,
    /// Saluki-only: a signed decimal integer, optionally followed by an all-zero fraction. A leading
    /// `0` is decimal.
    DecimalInteger,
    /// Saluki-only: a decimal floating-point number, with no `_` separators or hexadecimal form.
    DecimalFloat,
    /// Saluki-only: a string list split on whitespace, with no JSON form.
    WhitespaceList,
    /// Saluki-only: a string list that is either a JSON array of strings or one string.
    ///
    /// A value that is a JSON array of strings is that list. Any other value is one item, trimmed,
    /// with its inner spaces kept, so an OTTL condition with spaces works as written. This includes a
    /// value that starts with `[` but is not a JSON array of strings, such as an OTTL condition that
    /// starts with a list literal. A blank value is an empty list.
    JsonArrayOrSingleString,
}

/// Decodes `raw` into the JSON value `how` prescribes.
///
/// # Errors
///
/// Returns a human-readable message when `raw` is malformed for `how` (invalid JSON, a bad boolean
/// or number, or a `traces_span` token that is not `name=rate`). The caller pairs it with the
/// environment variable name.
pub fn decode(raw: &str, how: EnvDecode) -> Result<Value, String> {
    match how {
        EnvDecode::Json | EnvDecode::JsonValue => parse_json(raw),
        EnvDecode::JsonArrayOrRawString => Ok(match parse_json(raw) {
            Ok(array @ Value::Array(_)) => array,
            _ => Value::String(raw.to_string()),
        }),
        EnvDecode::JsonArrayOrEmpty => Ok(json_array_or_empty(raw).unwrap_or_else(|_| Value::Array(Vec::new()))),
        EnvDecode::JsonMapArrayOrEmpty => Ok(json_map_array_or_empty(raw).unwrap_or_else(|_| Value::Array(Vec::new()))),
        EnvDecode::JsonObjectOrEmpty => Ok(json_object_or_empty(raw).unwrap_or_else(|_| Value::Object(Map::new()))),
        EnvDecode::CommaSeparated => Ok(comma_separated(raw)),
        EnvDecode::CommaAndSpaceSeparated => Ok(comma_and_space_separated(raw)),
        EnvDecode::CommaThenSpaceSeparated => Ok(comma_then_space_separated(raw)),
        EnvDecode::CsvCommaSeparated => Ok(string_array(csv_comma_separated(raw))),
        EnvDecode::JsonListOrCommaSeparated => json_list_or_split(raw, ','),
        EnvDecode::JsonListOrSpaceSeparated => json_list_or_split(raw, ' '),
        EnvDecode::TracesSpan => traces_span(raw),
        EnvDecode::RawString | EnvDecode::DurationString => Ok(Value::String(raw.to_string())),
        EnvDecode::Bool => cast_de::parse_bool(raw).map(Value::Bool),
        EnvDecode::Integer => cast_de::parse_i64(raw).map(|n| Value::Number(n.into())),
        EnvDecode::SaturatingInteger => cast_de::parse_i64_saturating(raw).map(|n| Value::Number(n.into())),
        EnvDecode::Float => cast_de::parse_f64(raw).map(finite_number),
        EnvDecode::StringList => Ok(string_array(cast_de::parse_string_list(raw))),
        EnvDecode::DecimalInteger => cast_de::parse_decimal_i64(raw).map(|n| Value::Number(n.into())),
        EnvDecode::DecimalFloat => cast_de::parse_decimal_f64(raw).map(finite_number),
        EnvDecode::WhitespaceList => Ok(string_array(raw.split_whitespace())),
        EnvDecode::JsonArrayOrSingleString => json_array_or_single_string(raw),
    }
}

/// Parses generic JSON without the Datadog reader's collection fallbacks.
///
/// Saluki-only callers also use this function and reject malformed JSON.
fn parse_json(raw: &str) -> Result<Value, String> {
    serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {e}"))
}

/// Decodes a JSON array of strings, or reads any other value as one item.
///
/// A value that is a JSON array of strings is that list. Any other value is one item, trimmed of
/// leading and trailing whitespace. This includes a value that starts with `[` but is not a JSON
/// array of strings, such as the OTTL condition `["a"] == attributes["x"]`. A blank value is an
/// empty list. The decode never fails.
fn json_array_or_single_string(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') {
        if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
            return Ok(string_array(list));
        }
    }
    Ok(string_array(Some(trimmed).filter(|item| !item.is_empty())))
}

/// [`EnvDecode::JsonArrayOrEmpty`]: the JSON array in `raw`, or an empty array for `null`.
///
/// # Errors
///
/// Returns a message for invalid JSON or a value other than an array or `null`.
/// The environment reader logs the message and reads an empty array.
pub(crate) fn json_array_or_empty(raw: &str) -> Result<Value, String> {
    match parse_json(raw)? {
        array @ Value::Array(_) => Ok(array),
        Value::Null => Ok(Value::Array(Vec::new())),
        _ => Err("not a JSON array".to_string()),
    }
}

/// [`EnvDecode::JsonMapArrayOrEmpty`]: retains the Agent's partial list after a map-element type error.
///
/// # Errors
///
/// Returns a message for invalid JSON or a value other than an array or `null`.
pub(crate) fn json_map_array_or_empty(raw: &str) -> Result<Value, String> {
    let mut array = json_array_or_empty(raw)?;
    if let Value::Array(items) = &mut array {
        for (index, item) in items.iter_mut().enumerate() {
            if !item.is_object() && !item.is_null() {
                warn!(
                    index,
                    "JSON map-list element isn't an object. Reading it as null, as the Datadog Agent does."
                );
                *item = Value::Null;
            }
        }
    }
    Ok(array)
}

/// [`EnvDecode::JsonObjectOrEmpty`]: the JSON object in `raw`.
///
/// Like the Agent's `json.Unmarshal` into a map, `null` is an empty map with no error.
///
/// # Errors
///
/// Returns a message when `raw` isn't valid JSON, or holds a value other than an object or `null`. The caller reads the
/// value as an empty map, and logs the message with the name of the environment variable.
pub(crate) fn json_object_or_empty(raw: &str) -> Result<Value, String> {
    match serde_json::from_str(raw) {
        Ok(object @ Value::Object(_)) => Ok(object),
        Ok(Value::Null) => Ok(Value::Object(Map::new())),
        Ok(_) => Err("not a JSON object".to_string()),
        Err(error) => Err(format!("invalid JSON: {error}")),
    }
}

/// `env_parser: comma_separated` (`ParseEnvSplitComma`, `config.go:704`).
///
/// `strings.Split` on `,` with no trimming; an empty string yields an empty list (the Agent's
/// explicit special case), not a one-element list containing `""`.
fn comma_separated(raw: &str) -> Value {
    if raw.is_empty() {
        return Value::Array(Vec::new());
    }
    string_array(raw.split(','))
}

/// `env_parser: comma_and_space_separated` (`ParseEnvSplitCommaAndSpace`, `helper/env.go:87`).
///
/// `strings.FieldsFunc` on `,` or space: consecutive separators collapse and empty fields are
/// dropped.
fn comma_and_space_separated(raw: &str) -> Value {
    string_array(raw.split([',', ' ']).filter(|s| !s.is_empty()))
}

/// `env_parser: comma_then_space_separated` (`ParseEnvSplitCommaThenSpace`, `helper/env.go:99`).
///
/// If the string contains a comma, split on commas only; otherwise split on spaces. Each element is
/// trimmed, and empties are kept (`strings.Split` semantics), so `a,,b` yields three elements.
fn comma_then_space_separated(raw: &str) -> Value {
    let sep = if raw.contains(',') { ',' } else { ' ' };
    string_array(raw.split(sep).map(str::trim))
}

/// `env_parser: csv_comma_separated` (`ParseEnvCSVSplit`, `helper/env.go:69`).
///
/// The first record of `encoding/csv` with `TrimLeadingSpace` and `LazyQuotes` set, ported from
/// `Reader.readRecord`:
///
/// - Lines end at `\n`, and `\r\n` reads as `\n`. Empty lines before the record are skipped, and an
///   input with no record yields an empty list (the Agent logs `EOF` and yields an empty list).
/// - Leading whitespace is trimmed from every field. An unquoted field runs to the next `,` or the
///   end of the line, and keeps any `"` it contains.
/// - A field starting with `"` is quoted: `""` reads as `"`, the field ends at a `"` followed by
///   `,` or the end of the line, any other `"` is kept, and the field may span lines. A quoted field
///   that never closes runs to the end of the input.
///
/// With lazy quotes, `encoding/csv` has no other error for a first record, so this can't fail.
fn csv_comma_separated(raw: &str) -> Vec<String> {
    // `readLine` reads `\r\n` as `\n`, and drops a `\r` that ends the input.
    let normalized = raw.replace("\r\n", "\n");
    let mut lines = normalized
        .strip_suffix('\r')
        .unwrap_or(&normalized)
        .split_inclusive('\n');

    // Skip the empty lines before the record.
    let Some(mut line) = lines.find(|line| *line != "\n") else {
        return Vec::new();
    };

    let mut fields = Vec::new();
    loop {
        line = line.trim_start();
        if !line.starts_with('"') {
            match line.split_once(',') {
                Some((field, rest)) => {
                    fields.push(field.to_string());
                    line = rest;
                    continue;
                }
                None => {
                    fields.push(line.strip_suffix('\n').unwrap_or(line).to_string());
                    return fields;
                }
            }
        }

        // A quoted field.
        line = &line[1..];
        let mut field = String::new();
        loop {
            if let Some((before, after)) = line.split_once('"') {
                field.push_str(before);
                line = after;
                if let Some(rest) = line.strip_prefix('"') {
                    field.push('"');
                    line = rest;
                } else if let Some(rest) = line.strip_prefix(',') {
                    fields.push(field);
                    line = rest;
                    break;
                } else if line.is_empty() || line == "\n" {
                    fields.push(field);
                    return fields;
                } else {
                    field.push('"');
                }
            } else if !line.is_empty() {
                field.push_str(line);
                line = lines.next().unwrap_or("");
            } else {
                fields.push(field);
                return fields;
            }
        }
    }
}

/// `env_parser: json_list_or_{comma,space}_separated` (`jsonOrSplitBy`, `helper/env.go:120`).
///
/// A value delimited by `[` and `]` is parsed as a JSON string list, where a `null` element is an
/// empty string as in Go's `json.Unmarshal`; anything else is split on `sep`. The input is trimmed
/// before the `[...]` test. A JSON list that fails to parse propagates an error (the Agent logs and
/// yields nil).
///
/// https://github.com/DataDog/datadog-agent/blob/a682da124ffbc9ec820c118e3b2daaadff97623c/pkg/config/helper/env.go#L118-L131
fn json_list_or_split(raw: &str, sep: char) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        let list: Vec<Option<String>> =
            serde_json::from_str(trimmed).map_err(|e| format!("invalid JSON string list: {e}"))?;
        return Ok(string_array(list.into_iter().map(Option::unwrap_or_default)));
    }
    Ok(string_array(trimmed.split(sep)))
}

/// `env_parser: traces_span` (`parseAnalyzedSpans`, `helper/env.go:35`).
///
/// `service|operation=rate,...` into `{ "service|operation": rate }`. An empty string yields an
/// empty object; a token that is not `name=rate` with a numeric rate propagates an error.
///
/// https://github.com/DataDog/datadog-agent/blob/a682da124ffbc9ec820c118e3b2daaadff97623c/pkg/config/helper/env.go#L23-L63
fn traces_span(raw: &str) -> Result<Value, String> {
    let mut map = Map::new();
    if raw.is_empty() {
        return Ok(Value::Object(map));
    }
    for token in raw.split(',') {
        let (name, rate) = token
            .split_once('=')
            .ok_or_else(|| "bad traces_span token: expected name=rate".to_string())?;
        // Unlike `parse_f64`, the Agent's `strconv.ParseFloat` here does not trim whitespace.
        let rate = Some(rate)
            .filter(|rate| rate.trim() == *rate)
            .and_then(|rate| cast_de::parse_f64(rate).ok())
            .ok_or_else(|| "bad traces_span rate: expected a number".to_string())?;
        map.insert(name.to_string(), finite_number(rate));
    }
    Ok(Value::Object(map))
}

/// A JSON number for a float the `cast_de` parsers accepted, which they guarantee is finite.
fn finite_number(parsed: f64) -> Value {
    Value::Number(Number::from_f64(parsed).expect("a finite float is a JSON number"))
}

/// Collects strings into a JSON array of strings.
fn string_array<S: AsRef<str>, I: IntoIterator<Item = S>>(items: I) -> Value {
    Value::Array(
        items
            .into_iter()
            .map(|s| Value::String(s.as_ref().to_string()))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn arr(items: &[&str]) -> Value {
        json!(items)
    }

    #[test]
    fn json_parses_arbitrary_documents() {
        assert_eq!(decode(r#"["a","b"]"#, EnvDecode::Json).unwrap(), arr(&["a", "b"]));
        assert_eq!(
            decode(r#"{"k":["v"]}"#, EnvDecode::JsonValue).unwrap(),
            json!({"k": ["v"]})
        );
        assert!(decode("{bad", EnvDecode::Json).is_err());
    }

    #[test]
    fn json_array_or_raw_string_keeps_anything_but_a_json_array_as_a_string() {
        assert_eq!(
            decode(r#"[{"name":"x"}]"#, EnvDecode::JsonArrayOrRawString).unwrap(),
            json!([{"name": "x"}])
        );
        for raw in ["- name: x", r#"{"name":"x"}"#, "5", "true", "null", r#""x""#] {
            assert_eq!(
                decode(raw, EnvDecode::JsonArrayOrRawString).unwrap(),
                Value::String(raw.into()),
                "{raw}"
            );
        }
    }

    #[test]
    fn json_array_or_empty_reads_anything_but_a_json_array_as_an_empty_array() {
        assert_eq!(
            decode(r#"["a","b"]"#, EnvDecode::JsonArrayOrEmpty).unwrap(),
            arr(&["a", "b"])
        );
        for raw in ["null", "not json", "a b", r#"{"a":"b"}"#, r#""a""#, "5"] {
            assert_eq!(decode(raw, EnvDecode::JsonArrayOrEmpty).unwrap(), arr(&[]), "{raw}");
        }
    }

    #[test]
    fn json_map_array_or_empty_preserves_partial_maps_like_parse_env_json() {
        // ParseEnvJSON unmarshals the complete array even after an element type error.
        for (raw, expected) in [
            (r#"[{"name":"x"}]"#, json!([{"name": "x"}])),
            (r#"["cr-a","cr-b"]"#, json!([null, null])),
            (
                r#"[{"name":"x"},7,null,[],{"name":"y"}]"#,
                json!([{"name": "x"}, null, null, null, {"name": "y"}]),
            ),
            ("[not json", json!([])),
            ("null", json!([])),
            (r#"{"name":"x"}"#, json!([])),
            ("5", json!([])),
        ] {
            assert_eq!(decode(raw, EnvDecode::JsonMapArrayOrEmpty).unwrap(), expected, "{raw}");
        }
    }

    #[test]
    fn generic_json_decoding_stays_strict_for_saluki_callers() {
        for how in [EnvDecode::Json, EnvDecode::JsonValue] {
            for raw in ["not json", "{bad", "[bad]"] {
                assert!(decode(raw, how).is_err(), "{how:?}: {raw}");
            }
        }
    }

    #[test]
    fn json_object_or_empty_reads_anything_but_a_json_object_as_an_empty_object() {
        assert_eq!(
            decode(r#"{"exclude":["a:b"]}"#, EnvDecode::JsonObjectOrEmpty).unwrap(),
            json!({"exclude": ["a:b"]})
        );
        for raw in ["null", "not json", r#"["a:b"]"#, r#""a:b""#, "5", "true"] {
            assert_eq!(decode(raw, EnvDecode::JsonObjectOrEmpty).unwrap(), json!({}), "{raw}");
        }
    }

    #[test]
    fn comma_separated_does_not_trim() {
        assert_eq!(decode("a, b", EnvDecode::CommaSeparated).unwrap(), arr(&["a", " b"]));
        assert_eq!(decode("", EnvDecode::CommaSeparated).unwrap(), Value::Array(vec![]));
    }

    #[test]
    fn comma_and_space_drops_empties() {
        assert_eq!(
            decode("a, b c,,d", EnvDecode::CommaAndSpaceSeparated).unwrap(),
            arr(&["a", "b", "c", "d"])
        );
    }

    #[test]
    fn comma_then_space_keeps_empties_and_trims() {
        assert_eq!(
            decode("a,,b", EnvDecode::CommaThenSpaceSeparated).unwrap(),
            arr(&["a", "", "b"])
        );
        assert_eq!(
            decode("a b  c", EnvDecode::CommaThenSpaceSeparated).unwrap(),
            arr(&["a", "b", "", "c"])
        );
    }

    #[test]
    fn csv_comma_separated_reads_the_first_record_like_encoding_csv() {
        // Expected values are the output of Go's `encoding/csv` with the Agent's reader settings.
        let cases: &[(&str, &[&str])] = &[
            ("", &[]),
            ("\n\n", &[]),
            ("a", &["a"]),
            ("a, b ,  c", &["a", "b ", "c"]),
            (
                "(GET|POST) /healthcheck,GET /ping",
                &["(GET|POST) /healthcheck", "GET /ping"],
            ),
            (r#""a,b",c"#, &["a,b", "c"]),
            (r#""a""b",c"#, &["a\"b", "c"]),
            (r#"a"b,c"#, &["a\"b", "c"]),
            (r#""a"b,c"#, &["a\"b,c"]),
            (r#""a" ,b"#, &["a\" ,b"]),
            (r#""unterminated,x"#, &["unterminated,x"]),
            ("a\nb", &["a"]),
            ("\n\na,b\nc", &["a", "b"]),
            ("\"a\nb\",c", &["a\nb", "c"]),
            ("a,b\r\n", &["a", "b"]),
            ("a,b\r", &["a", "b"]),
            ("a,\n", &["a", ""]),
            (r#""a","#, &["a", ""]),
            ("  ", &[""]),
            ("\u{a0}a,\tb", &["a", "b"]),
        ];
        for (raw, expected) in cases {
            assert_eq!(
                decode(raw, EnvDecode::CsvCommaSeparated).unwrap(),
                arr(expected),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn json_list_or_comma_takes_either_branch() {
        assert_eq!(
            decode(r#"  ["a","b"] "#, EnvDecode::JsonListOrCommaSeparated).unwrap(),
            arr(&["a", "b"])
        );
        assert_eq!(
            decode("a,b", EnvDecode::JsonListOrCommaSeparated).unwrap(),
            arr(&["a", "b"])
        );
        assert!(decode("[bad", EnvDecode::JsonListOrCommaSeparated).is_ok()); // no closing ], so split
        assert!(decode(r#"["unterminated"#, EnvDecode::JsonListOrCommaSeparated).is_ok());
        assert!(decode("[1,2]", EnvDecode::JsonListOrCommaSeparated).is_err()); // JSON list of non-strings
    }

    #[test]
    fn json_list_reads_a_null_element_as_an_empty_string() {
        assert_eq!(
            decode(r#"["a",null]"#, EnvDecode::JsonListOrSpaceSeparated).unwrap(),
            arr(&["a", ""])
        );
    }

    #[test]
    fn json_list_or_space_splits_on_space() {
        assert_eq!(
            decode("a b", EnvDecode::JsonListOrSpaceSeparated).unwrap(),
            arr(&["a", "b"])
        );
    }

    #[test]
    fn traces_span_errors_do_not_include_raw_values() {
        for raw in ["sensitive-token", "sensitive-token=not-a-rate"] {
            let error = decode(raw, EnvDecode::TracesSpan).unwrap_err();
            assert!(!error.contains("sensitive-token"), "{error}");
            assert!(error.contains("expected"), "{error}");
        }
    }

    #[test]
    fn traces_span_builds_a_rate_map() {
        assert_eq!(
            decode("svc|op=0.5,other|op2=1", EnvDecode::TracesSpan).unwrap(),
            json!({ "svc|op": 0.5, "other|op2": 1.0 })
        );
        assert_eq!(
            decode("svc|op=0x1p-1,other|op2=1_0", EnvDecode::TracesSpan).unwrap(),
            json!({ "svc|op": 0.5, "other|op2": 10.0 })
        );
        assert_eq!(decode("", EnvDecode::TracesSpan).unwrap(), json!({}));
        assert!(decode("svc|op", EnvDecode::TracesSpan).is_err());
        assert!(decode("svc|op=notnum", EnvDecode::TracesSpan).is_err());
        assert!(decode("svc|op= 0.5", EnvDecode::TracesSpan).is_err());
    }

    #[test]
    fn scalar_fallbacks() {
        assert_eq!(decode("hello", EnvDecode::RawString).unwrap(), json!("hello"));
        assert_eq!(decode("true", EnvDecode::Bool).unwrap(), json!(true));
        assert_eq!(decode("T", EnvDecode::Bool).unwrap(), json!(true));
        assert!(decode("yes", EnvDecode::Bool).is_err());
        assert_eq!(decode("9125", EnvDecode::Integer).unwrap(), json!(9125));
        assert_eq!(decode("9125.0", EnvDecode::Integer).unwrap(), json!(9125));
        assert!(decode("9125.5", EnvDecode::Integer).is_err());
        assert_eq!(decode("1.5", EnvDecode::Float).unwrap(), json!(1.5));
    }

    #[test]
    fn string_list_follows_the_go_slice_cast() {
        for (raw, expected) in cast_de::STRING_LIST_CASES {
            assert_eq!(decode(raw, EnvDecode::StringList).unwrap(), arr(expected), "{raw:?}");
        }
    }

    #[test]
    fn integer_reads_the_go_base_prefixes() {
        for (raw, expected) in [
            ("0x10", 16),
            ("010", 8),
            ("0b11", 3),
            ("0o17", 15),
            ("1_000", 1000),
            ("-0x10", -16),
        ] {
            assert_eq!(decode(raw, EnvDecode::Integer).unwrap(), json!(expected), "{raw}");
        }
        // An invalid octal digit reads as 0, as with the Agent's integer getter.
        assert_eq!(decode("08", EnvDecode::Integer).unwrap(), json!(0));
        assert!(decode("08.", EnvDecode::Integer).is_err());
    }

    #[test]
    fn saturating_integer_clamps_a_value_that_integer_rejects_as_out_of_range() {
        assert!(decode("9223372036854775808", EnvDecode::Integer).is_err());
        assert_eq!(
            decode("9223372036854775808", EnvDecode::SaturatingInteger).unwrap(),
            json!(i64::MAX)
        );
        assert_eq!(
            decode("-9223372036854775809", EnvDecode::SaturatingInteger).unwrap(),
            json!(i64::MIN)
        );
    }

    #[test]
    fn float_reads_go_literals() {
        assert_eq!(decode("0x1p4", EnvDecode::Float).unwrap(), json!(16.0));
        assert_eq!(decode("1_000.5", EnvDecode::Float).unwrap(), json!(1000.5));
        assert!(decode("0x10", EnvDecode::Float).is_err());
        assert!(decode("inf", EnvDecode::Float).is_err());
    }

    #[test]
    fn decimal_integer_keeps_a_leading_zero_decimal() {
        assert_eq!(decode("010", EnvDecode::DecimalInteger).unwrap(), json!(10));
        assert_eq!(decode("9125.0", EnvDecode::DecimalInteger).unwrap(), json!(9125));
        for rejected in ["0x10", "0b11", "1_000", "9125.5"] {
            assert!(decode(rejected, EnvDecode::DecimalInteger).is_err(), "{rejected}");
        }
    }

    #[test]
    fn decimal_float_has_no_go_only_spellings() {
        assert_eq!(decode("1.5e1", EnvDecode::DecimalFloat).unwrap(), json!(15.0));
        for rejected in ["0x1p4", "1_000.5", "inf"] {
            assert!(decode(rejected, EnvDecode::DecimalFloat).is_err(), "{rejected}");
        }
    }

    #[test]
    fn whitespace_list_never_reads_json() {
        assert_eq!(
            decode("env:prod  team:core", EnvDecode::WhitespaceList).unwrap(),
            arr(&["env:prod", "team:core"])
        );
        assert_eq!(
            decode(r#"["a","b"]"#, EnvDecode::WhitespaceList).unwrap(),
            arr(&[r#"["a","b"]"#])
        );
        assert_eq!(decode("   ", EnvDecode::WhitespaceList).unwrap(), Value::Array(vec![]));
    }

    #[test]
    fn json_array_or_single_string_reads_a_json_array_with_spaces_in_its_items() {
        let condition = r#"attributes["http.route"] == "GET /x""#;
        let statement = r#"set(attributes["env"], "production") where resource.attributes["env"] == "staging""#;
        let raw = serde_json::to_string(&[condition, statement]).unwrap();
        assert_eq!(
            decode(&raw, EnvDecode::JsonArrayOrSingleString).unwrap(),
            arr(&[condition, statement])
        );
        // Whitespace around the array does not matter.
        assert_eq!(
            decode(" \n [\"a b\"] \n", EnvDecode::JsonArrayOrSingleString).unwrap(),
            arr(&["a b"])
        );
        assert_eq!(decode("[]", EnvDecode::JsonArrayOrSingleString).unwrap(), arr(&[]));
    }

    #[test]
    fn json_array_or_single_string_reads_any_other_value_as_one_item() {
        let condition = r#"attributes["http.route"] == "GET /x""#;
        let statement = r#"set(attributes["env"], "production") where resource.attributes["env"] == "staging""#;
        for item in [
            condition,
            statement,
            "env:prod  team:core",
            r#"attributes["probe"]=="drop""#,
        ] {
            assert_eq!(
                decode(item, EnvDecode::JsonArrayOrSingleString).unwrap(),
                arr(&[item]),
                "{item:?}"
            );
        }
        // A bracket that is not the first character is not JSON.
        assert_eq!(
            decode(r#"a ["b"]"#, EnvDecode::JsonArrayOrSingleString).unwrap(),
            arr(&[r#"a ["b"]"#])
        );
    }

    #[test]
    fn json_array_or_single_string_trims_the_item_and_reads_a_blank_value_as_empty() {
        assert_eq!(
            decode("  \n a == 1 \t\n", EnvDecode::JsonArrayOrSingleString).unwrap(),
            arr(&["a == 1"])
        );
        for blank in ["", "   ", "\n\t"] {
            assert_eq!(
                decode(blank, EnvDecode::JsonArrayOrSingleString).unwrap(),
                arr(&[]),
                "{blank:?}"
            );
        }
    }

    #[test]
    fn json_array_or_single_string_reads_a_bracket_prefixed_non_array_value_as_one_item() {
        for raw in [
            r#"["a","b"] c"#,
            r#"["unterminated"#,
            "[a, b]",
            "[1, 2]",
            r#"[["nested"]]"#,
            r#"["a",]"#,
            "[",
            r#"["prod"]==[attributes["env"]]"#,
            r#"["a"] != attributes["x"]"#,
            r#"[1,2] == attributes["y"]"#,
        ] {
            assert_eq!(
                decode(raw, EnvDecode::JsonArrayOrSingleString).unwrap(),
                arr(&[raw]),
                "{raw:?}"
            );
        }
        // The item is trimmed.
        assert_eq!(
            decode("  [a, b]\n", EnvDecode::JsonArrayOrSingleString).unwrap(),
            arr(&["[a, b]"])
        );
    }

    #[test]
    fn duration_is_carried_through_as_a_string() {
        // A duration leaf stays shape-tolerant; the raw text reaches `duration_de` unchanged.
        assert_eq!(decode("10s", EnvDecode::DurationString).unwrap(), json!("10s"));
        assert_eq!(decode("30", EnvDecode::DurationString).unwrap(), json!("30"));
    }
}
