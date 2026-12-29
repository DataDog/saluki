//! Renders OTLP attribute values as strings.

use std::{borrow::Cow, io};

use base64::{engine::general_purpose, Engine as _};
use otlp_protos::opentelemetry::proto::common::v1::any_value::Value as OtlpValue;
use serde::Serialize;
use serde_json::{
    ser::{Formatter, Serializer},
    Map as JsonMap, Value as JsonValue,
};

/// Renders an OTLP value as a string, as the Datadog Agent does wherever it needs a string.
///
/// The Agent converts values with `pcommon.Value.AsString` from the OpenTelemetry Collector's `pdata` module
/// ([source](https://github.com/open-telemetry/opentelemetry-collector/blob/pdata/v1.72.0/pdata/pcommon/value.go)):
///
/// | Value | String |
/// |---|---|
/// | String | The string itself |
/// | Boolean | `true` or `false` |
/// | Integer | Decimal, as in `-12` |
/// | Double | The ES6 number format, as in `1.5`, `1e+21`, and `-0`, with `NaN`, `Infinity`, and `-Infinity` spelled out |
/// | Bytes | Base64, with padding |
/// | Absent | The empty string |
/// | Array or map | JSON, as [`otlp_value_as_raw`] describes, or the empty string if a kept value is a NaN or infinity |
///
/// # Missing
///
/// The JSON of arrays and maps differs from `pcommon` (#3920): U+2028 and U+2029 aren't escaped.
pub(crate) fn otlp_value_as_string(value: Option<&OtlpValue>) -> Cow<'_, str> {
    match value {
        Some(OtlpValue::ArrayValue(_) | OtlpValue::KvlistValue(_)) => {
            let Some(json) = otlp_value_as_raw(value) else {
                return Cow::Borrowed("");
            };
            // As `serde_json::to_string` does, start with room for a short value.
            let mut out = Vec::with_capacity(128);
            write_json_with_go_doubles(&mut out, &json).expect("writing JSON to a vector doesn't fail");
            Cow::Owned(String::from_utf8(out).expect("JSON written from strings is UTF-8"))
        }
        scalar => otlp_scalar_as_string(scalar),
    }
}

/// Converts an OTLP value into JSON, as `pcommon.Value.AsRaw` converts it before `AsString` encodes it.
///
/// - Absent values, and empty bytes, are `null`. Other bytes are base64 strings.
/// - The last of duplicate map keys wins. `AsRaw` builds a Go map, so a later key replaces an earlier one before Go
///   encodes the JSON and rejects non-finite doubles. Only the value of the last of duplicate keys is converted here, so
///   an overwritten value can't fail the conversion either.
///
/// Returns `None` if a kept value is a NaN or infinite double, which Go's `json.Encoder` rejects.
fn otlp_value_as_raw(value: Option<&OtlpValue>) -> Option<JsonValue> {
    Some(match value {
        None => JsonValue::Null,
        Some(OtlpValue::StringValue(v)) => JsonValue::String(v.clone()),
        Some(OtlpValue::BoolValue(v)) => JsonValue::Bool(*v),
        Some(OtlpValue::IntValue(v)) => JsonValue::Number((*v).into()),
        Some(OtlpValue::DoubleValue(v)) => JsonValue::Number(serde_json::Number::from_f64(*v)?),
        // `AsRaw` copies bytes by appending them to a nil slice, so empty bytes stay nil, which is `null`.
        Some(OtlpValue::BytesValue(bytes)) if bytes.is_empty() => JsonValue::Null,
        Some(OtlpValue::BytesValue(bytes)) => JsonValue::String(general_purpose::STANDARD.encode(bytes)),
        Some(OtlpValue::ArrayValue(array)) => JsonValue::Array(
            array
                .values
                .iter()
                .map(|item| otlp_value_as_raw(item.value.as_ref()))
                .collect::<Option<_>>()?,
        ),
        Some(OtlpValue::KvlistValue(kvlist)) => {
            // From the last entry back, so the first of each key that's seen is the one that wins.
            let mut obj = JsonMap::new();
            for kv in kvlist.values.iter().rev() {
                if !obj.contains_key(&kv.key) {
                    let value = kv.value.as_ref().and_then(|wrapper| wrapper.value.as_ref());
                    obj.insert(kv.key.clone(), otlp_value_as_raw(value)?);
                }
            }
            JsonValue::Object(obj)
        }
    })
}

/// Renders a scalar OTLP value the way `pcommon.Value.AsString` does. An absent value is the empty string.
pub(crate) fn otlp_scalar_as_string(value: Option<&OtlpValue>) -> Cow<'_, str> {
    match value {
        Some(OtlpValue::StringValue(value)) => Cow::Borrowed(value.as_str()),
        Some(OtlpValue::BoolValue(value)) => Cow::Borrowed(if *value { "true" } else { "false" }),
        Some(OtlpValue::IntValue(value)) => Cow::Owned(value.to_string()),
        Some(OtlpValue::DoubleValue(value)) => {
            Cow::Owned(format_double(&mut ryu_js::Buffer::new(), *value).to_string())
        }
        Some(OtlpValue::BytesValue(value)) => Cow::Owned(general_purpose::STANDARD.encode(value)),
        // Callers flatten arrays and maps, so they never reach this point.
        Some(OtlpValue::ArrayValue(_) | OtlpValue::KvlistValue(_)) | None => Cow::Borrowed(""),
    }
}

/// Formats a double as `pcommon`'s `float64AsString` and Go's `encoding/json` do: as `ryu-js` formats it, in the ES6
/// number format, except that Go keeps the sign of negative zero.
fn format_double(buffer: &mut ryu_js::Buffer, value: f64) -> &str {
    if value == 0.0 && value.is_sign_negative() {
        // ES6 writes `-0.0` as `0`.
        return "-0";
    }
    buffer.format(value)
}

/// A `serde_json` formatter that writes doubles as [`format_double`] does.
struct GoDoubleFormatter;

impl Formatter for GoDoubleFormatter {
    fn write_f64<W: ?Sized + io::Write>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        writer.write_all(format_double(&mut ryu_js::Buffer::new(), value).as_bytes())
    }
}

/// Writes `value` as JSON with `serde_json`, with doubles in Go's layout.
///
/// Strings are escaped as `serde_json` escapes them: unlike Go, it doesn't escape `<`, `>`, `&`, U+2028, or U+2029.
pub(crate) fn write_json_with_go_doubles<W: io::Write, T: ?Sized + Serialize>(
    writer: W, value: &T,
) -> serde_json::Result<()> {
    value.serialize(&mut Serializer::with_formatter(writer, GoDoubleFormatter))
}

/// Renders an OTLP value as a string for trace-level attributes and debug output. Arrays and maps become JSON.
///
/// This isn't `pcommon.Value.AsString`: doubles use Rust's formatting and bytes become a `<N bytes>`
/// placeholder. Use [`otlp_value_as_string`] to render a value the way the Agent does.
pub(crate) fn otlp_value_to_string(value: &OtlpValue) -> Option<String> {
    match value {
        OtlpValue::StringValue(v) => Some(v.clone()),
        OtlpValue::BoolValue(v) => Some(if *v { "true" } else { "false" }.to_string()),
        OtlpValue::IntValue(v) => Some(v.to_string()),
        OtlpValue::DoubleValue(v) => Some(v.to_string()),
        OtlpValue::BytesValue(bytes) => Some(format!("<{} bytes>", bytes.len())),
        OtlpValue::ArrayValue(_) | OtlpValue::KvlistValue(_) => {
            otlp_value_to_json_value(value).map(|json| json.to_string())
        }
    }
}

/// Converts an OTLP value into JSON. Bytes become base64 strings, and absent values in arrays and maps are dropped.
pub(crate) fn otlp_value_to_json_value(value: &OtlpValue) -> Option<JsonValue> {
    match value {
        OtlpValue::StringValue(v) => Some(JsonValue::String(v.clone())),
        OtlpValue::BoolValue(v) => Some(JsonValue::Bool(*v)),
        OtlpValue::IntValue(v) => Some(JsonValue::Number((*v).into())),
        OtlpValue::DoubleValue(v) => serde_json::Number::from_f64(*v).map(JsonValue::Number),
        OtlpValue::BytesValue(bytes) => Some(JsonValue::String(general_purpose::STANDARD.encode(bytes))),
        OtlpValue::ArrayValue(array) => {
            let mut arr = Vec::with_capacity(array.values.len());
            for item in &array.values {
                if let Some(inner) = item.value.as_ref().and_then(otlp_value_to_json_value) {
                    arr.push(inner);
                }
            }
            Some(JsonValue::Array(arr))
        }
        OtlpValue::KvlistValue(kvlist) => {
            let mut obj = JsonMap::new();
            for kv in &kvlist.values {
                if let Some(inner) = kv
                    .value
                    .as_ref()
                    .and_then(|wrapper| wrapper.value.as_ref())
                    .and_then(otlp_value_to_json_value)
                {
                    obj.insert(kv.key.clone(), inner);
                }
            }
            Some(JsonValue::Object(obj))
        }
    }
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::common::v1::{AnyValue, ArrayValue, KeyValue, KeyValueList};

    use super::*;

    fn any(value: Option<OtlpValue>) -> AnyValue {
        AnyValue { value }
    }

    fn array(values: Vec<Option<OtlpValue>>) -> OtlpValue {
        OtlpValue::ArrayValue(ArrayValue {
            values: values.into_iter().map(any).collect(),
        })
    }

    fn map(entries: Vec<(&str, Option<OtlpValue>)>) -> OtlpValue {
        OtlpValue::KvlistValue(KeyValueList {
            values: entries
                .into_iter()
                .map(|(key, value)| KeyValue {
                    key: key.to_string(),
                    value: Some(any(value)),
                })
                .collect(),
        })
    }

    fn string(value: &str) -> Option<OtlpValue> {
        Some(OtlpValue::StringValue(value.to_string()))
    }

    fn double(value: f64) -> Option<OtlpValue> {
        Some(OtlpValue::DoubleValue(value))
    }

    fn bytes(value: &[u8]) -> Option<OtlpValue> {
        Some(OtlpValue::BytesValue(value.to_vec()))
    }

    #[test]
    fn otlp_value_as_string_matches_pcommon_for_scalars() {
        // The Agent's output for each value, from `pcommon.Value.AsString` in `pdata` v1.72.0.
        for (value, expected) in [
            (None, ""),
            (string(""), ""),
            (string("plain <&> \u{2028} \"text\""), "plain <&> \u{2028} \"text\""),
            (Some(OtlpValue::BoolValue(true)), "true"),
            (Some(OtlpValue::BoolValue(false)), "false"),
            (Some(OtlpValue::IntValue(i64::MIN)), "-9223372036854775808"),
            (Some(OtlpValue::IntValue(i64::MAX)), "9223372036854775807"),
            (bytes(&[0x00, 0xff, 0xfe, b'a']), "AP/+YQ=="),
            (bytes(b""), ""),
        ] {
            assert_eq!(otlp_value_as_string(value.as_ref()), expected, "{value:?}");
        }
    }

    #[test]
    fn otlp_value_as_string_matches_pcommon_for_arrays_and_maps() {
        // The Agent's output for each value, from `pcommon.Value.AsString` in `pdata` v1.72.0.
        for (name, value, expected) in [
            (
                "absent and empty bytes are null",
                map(vec![("absent", None), ("eb", bytes(b"")), ("s", string("x"))]),
                r#"{"absent":null,"eb":null,"s":"x"}"#,
            ),
            (
                "absent and empty bytes in an array are null",
                array(vec![Some(OtlpValue::IntValue(1)), None, bytes(b"")]),
                "[1,null,null]",
            ),
            ("bytes are base64", array(vec![bytes(b"hi")]), r#"["aGk="]"#),
            (
                "keys are sorted and the last duplicate wins",
                map(vec![("b", string("first")), ("a", double(2.5)), ("b", string("last"))]),
                r#"{"a":2.5,"b":"last"}"#,
            ),
            (
                "a NaN empties the string",
                map(vec![("a", string("x")), ("nan", double(f64::NAN))]),
                "",
            ),
            (
                "a nested infinity empties the string",
                array(vec![Some(map(vec![("inf", double(f64::INFINITY))]))]),
                "",
            ),
            (
                "doubles use Go's layout",
                array(vec![
                    double(1.0),
                    double(2.5),
                    double(-0.0),
                    double(1e20),
                    double(1e21),
                    double(1e-6),
                    double(1e-7),
                ]),
                "[1,2.5,-0,100000000000000000000,1e+21,0.000001,1e-7]",
            ),
            (
                "nested doubles use Go's layout",
                map(vec![("m", Some(map(vec![("w", double(5.0))])))]),
                r#"{"m":{"w":5}}"#,
            ),
            (
                "an overwritten NaN doesn't empty the string",
                map(vec![("k", double(f64::NAN)), ("k", string("last wins"))]),
                r#"{"k":"last wins"}"#,
            ),
            (
                "the last duplicate wins across types",
                map(vec![
                    ("k", Some(map(vec![("x", string("y"))]))),
                    ("k", Some(OtlpValue::IntValue(2))),
                ]),
                r#"{"k":2}"#,
            ),
            ("an empty array", array(vec![]), "[]"),
            ("an empty map", map(vec![]), "{}"),
            (
                "an array of every type",
                array(vec![
                    None,
                    string("s"),
                    Some(OtlpValue::BoolValue(true)),
                    Some(OtlpValue::IntValue(-1)),
                    double(1.0),
                    bytes(b""),
                    bytes(b"hi"),
                    Some(array(vec![])),
                    Some(map(vec![])),
                ]),
                r#"[null,"s",true,-1,1,null,"aGk=",[],{}]"#,
            ),
            (
                "keys sort by their bytes",
                map(["z", "é", "a", "A", "_", "", "aa", "a.b", "😀", "ÿ", "Z", "1"]
                    .into_iter()
                    .map(|key| (key, string(key)))
                    .collect()),
                r#"{"":"","1":"1","A":"A","Z":"Z","_":"_","a":"a","a.b":"a.b","aa":"aa","z":"z","é":"é","ÿ":"ÿ","😀":"😀"}"#,
            ),
            (
                "control characters are escaped, and HTML characters aren't",
                array(vec![
                    string(&(0u8..0x20).map(char::from).collect::<String>()),
                    string("<script>&amp;</script>"),
                    string("quote \" backslash \\ slash / DEL \u{7f}"),
                    string("next \u{85} nbsp \u{a0} é 😀 \u{fffd} \u{feff}"),
                    Some(map(vec![("<key>&\"\n", string("value"))])),
                ]),
                concat!(
                    r#"["\u0000\u0001\u0002\u0003\u0004\u0005\u0006\u0007\b\t\n\u000b\f\r\u000e\u000f"#,
                    r#"\u0010\u0011\u0012\u0013\u0014\u0015\u0016\u0017\u0018\u0019\u001a\u001b\u001c\u001d\u001e\u001f","#,
                    r#""<script>&amp;</script>","quote \" backslash \\ slash / DEL "#,
                    "\u{7f}\",\"next \u{85} nbsp \u{a0} é 😀 \u{fffd} \u{feff}\",",
                    r#"{"<key>&\"\n":"value"}]"#,
                ),
            ),
            (
                "deep nesting",
                (0..20).fold(string("leaf").unwrap(), |inner, level| {
                    if level % 2 == 0 {
                        map(vec![(&format!("level{level}"), Some(inner))])
                    } else {
                        array(vec![Some(inner)])
                    }
                }),
                concat!(
                    r#"[{"level18":[{"level16":[{"level14":[{"level12":[{"level10":[{"level8":[{"level6":[{"level4":"#,
                    r#"[{"level2":[{"level0":"leaf"}]}]}]}]}]}]}]}]}]}]"#,
                ),
            ),
            (
                "a NaN in an array empties the string",
                array(vec![string("before"), double(f64::NAN)]),
                "",
            ),
            (
                "a negative infinity deep in a map empties the string",
                map(vec![
                    ("a", string("before")),
                    (
                        "b",
                        Some(array(vec![Some(map(vec![("c", double(f64::NEG_INFINITY))]))])),
                    ),
                ]),
                "",
            ),
        ] {
            assert_eq!(otlp_value_as_string(Some(&value)), expected, "{name}");
        }
    }

    proptest::proptest! {
        #[test]
        fn property_test_es6_doubles_read_back_and_use_es6_notation(bits: u64) {
            let value = f64::from_bits(bits);
            proptest::prop_assume!(value.is_finite());
            let mut buffer = ryu_js::Buffer::new();
            let written = format_double(&mut buffer, value);
            let read_back: f64 = written.parse().expect("the double reads back");
            proptest::prop_assert_eq!(read_back.to_bits(), value.to_bits(), "{}", written);
            let in_decimal_range = value == 0.0 || (1e-6..1e21).contains(&value.abs());
            proptest::prop_assert_eq!(!written.contains('e'), in_decimal_range, "{}", written);
            proptest::prop_assert!(!written.ends_with(".0"), "{}", written);
        }
    }

    #[test]
    fn format_double_matches_pcommon() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (1.5, "1.5"),
            (-2.25, "-2.25"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (1.5e-7, "1.5e-7"),
            (1e-10, "1e-10"),
            (1e20, "100000000000000000000"),
            (1e21, "1e+21"),
            (1.5e300, "1.5e+300"),
            (-1e21, "-1e+21"),
            (1.5e-6, "0.0000015"),
            (-1e-6, "-0.000001"),
            (9.999999999999999e-6, "0.000009999999999999999"),
            (1e-5, "0.00001"),
            (1e15, "1000000000000000"),
            (1e16, "10000000000000000"),
            (-1e16, "-10000000000000000"),
            (123456789012345680000.0, "123456789012345680000"),
            // The neighbors of the thresholds of the decimal layout.
            (9.999999999999997e-7, "9.999999999999997e-7"),
            (1.0000000000000002e-6, "0.0000010000000000000002"),
            (9.999999999999999e20, "999999999999999900000"),
            (1.0000000000000001e21, "1.0000000000000001e+21"),
            (-1.0, "-1"),
            (0.1, "0.1"),
            (1.0 / 3.0, "0.3333333333333333"),
            (100.0, "100"),
            (123456789012345678.0, "123456789012345680"),
            (9007199254740993.0, "9007199254740992"),
            (i64::MAX as f64, "9223372036854776000"),
            (1e100, "1e+100"),
            (1e-100, "1e-100"),
            (-f64::MAX, "-1.7976931348623157e+308"),
            (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
            (f64::MAX, "1.7976931348623157e+308"),
            (5e-324, "5e-324"),
            // Go breaks the tie between `1888570120608320.2` and `1888570120608320.3` to the even digit.
            (1888570120608320.2, "1888570120608320.2"),
            (1e15 + 0.25, "1000000000000000.2"),
            (1e15 + 0.75, "1000000000000000.8"),
            (-(1e15 + 0.25), "-1000000000000000.2"),
            (4503599627370495.5, "4503599627370495.5"),
            (4503599627370494.5, "4503599627370494.5"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(format_double(&mut ryu_js::Buffer::new(), value), expected, "{value:?}");
            // JSON has no NaN or infinities, so only finite doubles go through the formatter.
            if let Some(number) = serde_json::Number::from_f64(value) {
                let mut json = Vec::new();
                write_json_with_go_doubles(&mut json, &JsonValue::Number(number)).expect("the number is written");
                assert_eq!(
                    String::from_utf8(json).expect("the JSON is UTF-8"),
                    expected,
                    "{value:?}"
                );
            }
        }
    }
}
