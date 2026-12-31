//! Serde deserialization for list schema fields with multiple source shapes.
//!
//! String lists can arrive as sequences or space-separated environment strings. Map values
//! containing string lists can likewise arrive as scalars or sequences. Free-form object arrays can
//! arrive as sequences or JSON-encoded strings. These adapters normalize each form at the boundary.

use std::collections::HashMap;
use std::fmt;

use serde::de::{self, DeserializeOwned, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::Deserialize;
use tracing::warn;

use crate::cast_de::cast_to_string;

/// Deserialize a `Vec<String>` from either a sequence or a string.
///
/// A string is read as the Agent's `[]string` cast reads it (see
/// [`parse_string_list`](crate::cast_de::parse_string_list)): a JSON array of strings, else split on
/// whitespace. A null or a map is an empty list. Other scalar shapes are type errors.
///
/// A sequence is read item by item, as the Agent's `cast.ToStringSlice` reads it: each item is cast
/// with `cast.ToString`, so a number or a boolean is its string form and a null is an empty string.
/// `cast.ToString` cannot cast a map or a sequence item, and the Agent keeps the empty string that
/// it returns, without a warning. This function also reads such an item as an empty string, and
/// logs a warning, so that an item such as `- product: contentcontrol` does not reject a
/// configuration that the Agent runs with.
pub(crate) fn deserialize_space_separated_or_seq<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct SpaceSeparatedOrSeq;

    impl<'de> Visitor<'de> for SpaceSeparatedOrSeq {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a sequence or a string list")
        }

        fn visit_str<E: de::Error>(self, v: &str) -> Result<Vec<String>, E> {
            Ok(crate::cast_de::parse_string_list(v))
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<String>, A::Error> {
            let mut values = Vec::new();
            while let Some(item) = seq.next_element::<serde_json::Value>()? {
                let value = cast_to_string(&item).unwrap_or_else(|_| {
                    warn!(
                        %item,
                        "Reading a list item that is not a string, a number, or a boolean as an empty string. \
                         Write the item as a string, such as `\"key:value\"`."
                    );
                    String::new()
                });
                values.push(value);
            }
            Ok(values)
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vec<String>, A::Error> {
            while map.next_entry::<de::IgnoredAny, de::IgnoredAny>()?.is_some() {}
            warn!("Cannot read a map as a string list; using an empty list.");
            Ok(Vec::new())
        }

        fn visit_unit<E: de::Error>(self) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }

        fn visit_none<E: de::Error>(self) -> Result<Vec<String>, E> {
            Ok(Vec::new())
        }
    }

    deserializer.deserialize_any(SpaceSeparatedOrSeq)
}

/// Deserialize a JSON array from either a sequence or a JSON-encoded string.
///
/// The element type is inferred from the field; an element that does not fit it is a type error,
/// so the schema's item shape is enforced at the boundary. A null array is an empty array, and a
/// null element is the element type's default: the Agent reads a null in a `[]map[string]string`
/// as a nil (empty) map. An empty map reads as an empty list.
/// A malformed JSON string reads as an empty list with a warning.
pub(crate) fn deserialize_json_array_or_string<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    T: DeserializeOwned + Default,
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let value = match value {
        serde_json::Value::String(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(value) => value,
            Err(error) => {
                warn!(%error, "Cannot read a JSON-encoded list; using an empty list.");
                return Ok(Vec::new());
            }
        },
        value => value,
    };
    match value {
        serde_json::Value::Null => Ok(Vec::new()),
        serde_json::Value::Object(map) if map.is_empty() => Ok(Vec::new()),
        value => serde_json::from_value::<Vec<Option<T>>>(value)
            .map(|values| values.into_iter().map(Option::unwrap_or_default).collect())
            .map_err(de::Error::custom),
    }
}

/// Read `metric_filterlist_prefix` like the Agent's `structure.UnmarshalKey` consumer.
///
/// A non-empty map is lifted into a one-entry list. A string is not JSON-decoded: the consumer
/// rejects string entries, discards every rule, and continues with an empty list. Null entries keep
/// the existing empty-map representation; other consumers' typed element validation is unchanged.
///
/// The [Agent consumer] calls `UnmarshalKey` without `EnableStringUnmarshal`, which [gates JSON string decoding].
///
/// [Agent consumer]: https://github.com/DataDog/datadog-agent/blob/a682da124ffbc9ec820c118e3b2daaadff97623c/comp/filterlist/impl/filterlist.go#L103-L108
/// [gates JSON string decoding]: https://github.com/DataDog/datadog-agent/blob/a682da124ffbc9ec820c118e3b2daaadff97623c/pkg/config/structure/unmarshal.go#L103-L125
pub(crate) fn deserialize_metric_prefix_entries<'de, D>(
    deserializer: D,
) -> Result<Vec<serde_json::Map<String, serde_json::Value>>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde_json::Value;

    let value = Value::deserialize(deserializer)?;
    let values = match value {
        Value::Null => return Ok(Vec::new()),
        Value::Object(map) if map.is_empty() => return Ok(Vec::new()),
        Value::Object(map) => return Ok(vec![map]),
        Value::Array(values) => values,
        _ => {
            warn!("Cannot decode `metric_filterlist_prefix`; using no prefix rules.");
            return Ok(Vec::new());
        }
    };
    let mut entries = Vec::with_capacity(values.len());
    for value in values {
        match value {
            Value::Null => entries.push(serde_json::Map::new()),
            Value::Object(map) => entries.push(map),
            _ => {
                warn!("Cannot decode a `metric_filterlist_prefix` entry; using no prefix rules.");
                return Ok(Vec::new());
            }
        }
    }
    Ok(entries)
}

/// Deserialize string-list map values from either scalar strings or sequences.
///
/// Scalar values are normalized into one-element vectors. Unlike standalone string-list fields,
/// scalar map values are not split on whitespace because each scalar represents one complete value.
/// The map may also arrive as a JSON-encoded string (see
/// [`deserialize_map_or_json_string`](crate::cast_de::deserialize_map_or_json_string)).
pub(crate) fn deserialize_string_map_scalar_or_seq<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ScalarOrSeq {
        Scalar(String),
        Seq(Vec<String>),
    }

    let values = crate::cast_de::deserialize_map_or_json_string::<_, HashMap<String, ScalarOrSeq>>(deserializer)?;
    Ok(values
        .into_iter()
        .map(|(key, value)| {
            let value = match value {
                ScalarOrSeq::Scalar(value) => vec![value],
                ScalarOrSeq::Seq(values) => values,
            };
            (key, value)
        })
        .collect())
}

/// Read endpoint routing policies without the Agent's empty-map fallback.
///
/// A malformed policy must not remove an endpoint's restrictions and enable unrestricted routing.
pub(crate) fn deserialize_routing_allowlist<'de, D>(deserializer: D) -> Result<HashMap<String, Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    use serde_json::Value;

    let value = Value::deserialize(deserializer)?;
    let value = match value {
        Value::String(raw) => serde_json::from_str::<Value>(&raw).map_err(de::Error::custom)?,
        value => value,
    };
    if !value.is_object() && !value.is_null() {
        return Err(de::Error::custom("routing allowlist must be a map"));
    }
    deserialize_string_map_scalar_or_seq(value).map_err(de::Error::custom)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    #[derive(serde::Deserialize)]
    struct Holder {
        #[serde(deserialize_with = "deserialize_space_separated_or_seq")]
        list: Vec<String>,
    }

    fn parse(json: &str) -> Vec<String> {
        serde_json::from_str::<Holder>(json).unwrap().list
    }

    #[test]
    fn sequence_passes_through() {
        assert_eq!(parse(r#"{"list": ["a", "b"]}"#), vec!["a", "b"]);
        assert_eq!(parse(r#"{"list": []}"#), Vec::<String>::new());
    }

    #[test]
    fn space_separated_string_is_split() {
        assert_eq!(
            parse(r#"{"list": "env:prod team:core"}"#),
            vec!["env:prod", "team:core"]
        );
        assert_eq!(parse(r#"{"list": "solo"}"#), vec!["solo"]);
    }

    #[test]
    fn string_follows_the_go_slice_cast() {
        for (raw, expected) in crate::cast_de::STRING_LIST_CASES {
            let json = serde_json::json!({ "list": raw }).to_string();
            assert_eq!(parse(&json), *expected, "{raw:?}");
        }
    }

    #[test]
    fn whitespace_runs_and_padding_are_ignored() {
        assert_eq!(parse(r#"{"list": "  a   b  "}"#), vec!["a", "b"]);
        assert_eq!(parse(r#"{"list": ""}"#), Vec::<String>::new());
    }

    #[test]
    fn null_is_an_empty_list() {
        assert_eq!(parse(r#"{"list": null}"#), Vec::<String>::new());
    }

    #[test]
    fn wrong_shape_is_rejected() {
        assert!(serde_json::from_str::<Holder>(r#"{"list": 5}"#).is_err());
    }

    #[test]
    fn scalar_items_are_cast_to_strings() {
        // The Agent reads each item with `cast.ToString`, so a number or a boolean item is its string form, and a
        // null item is an empty string.
        assert_eq!(
            parse(r#"{"list": ["a", 123, -7, 1.5, true, null]}"#),
            vec!["a", "123", "-7", "1.5", "true", ""]
        );
    }

    #[test]
    fn compound_items_are_empty_strings() {
        // `cast.ToString` cannot cast a map or a sequence item, and `cast.ToStringSlice` keeps the empty string that it
        // returns. A YAML item such as `- product: contentcontrol` is a map, so it must not reject the whole list.
        assert_eq!(
            parse(r#"{"list": [{"product": "contentcontrol"}, "env:prod", ["nested"]]}"#),
            vec!["", "env:prod", ""]
        );
    }

    #[derive(serde::Deserialize)]
    struct MapHolder {
        #[serde(deserialize_with = "deserialize_string_map_scalar_or_seq")]
        map: HashMap<String, Vec<String>>,
    }

    fn parse_map(json: &str) -> HashMap<String, Vec<String>> {
        serde_json::from_str::<MapHolder>(json).unwrap().map
    }

    #[test]
    fn string_map_accepts_scalar_and_sequence_values() {
        let parsed = parse_map(r#"{"map":{"one":"api-key","many":["first","second"],"none":[]}}"#);
        assert_eq!(parsed["one"], ["api-key"]);
        assert_eq!(parsed["many"], ["first", "second"]);
        assert!(parsed["none"].is_empty());
    }

    #[test]
    fn string_map_reads_null_as_empty() {
        assert!(parse_map(r#"{"map":null}"#).is_empty());
        assert!(parse_map(r#"{"map":{}}"#).is_empty());
    }

    #[test]
    fn string_map_rejects_non_string_values() {
        assert!(serde_json::from_str::<MapHolder>(r#"{"map":{"endpoint":5}}"#).is_err());
    }

    #[test]
    fn string_map_accepts_a_json_encoded_string() {
        let parsed = parse_map(r#"{"map":"{\"one\":\"api-key\",\"many\":[\"first\",\"second\"]}"}"#);
        assert_eq!(parsed["one"], ["api-key"]);
        assert_eq!(parsed["many"], ["first", "second"]);
    }

    #[test]
    fn string_map_rejects_invalid_map_values() {
        let json = r#"{"map":"{\"endpoint\":5}"}"#;
        assert!(serde_json::from_str::<MapHolder>(json).is_err(), "{json}");
    }

    #[derive(serde::Deserialize)]
    struct JsonArrayHolder {
        #[serde(deserialize_with = "deserialize_json_array_or_string")]
        values: Vec<Value>,
    }

    #[test]
    fn json_array_accepts_a_sequence_or_encoded_string() {
        let sequence: JsonArrayHolder = serde_json::from_str(r#"{"values":[{"name":"one"}]}"#).unwrap();
        let encoded: JsonArrayHolder = serde_json::from_str(r#"{"values":"[{\"name\":\"one\"}]"}"#).unwrap();

        assert_eq!(sequence.values, encoded.values);
        assert_eq!(sequence.values, [serde_json::json!({ "name": "one" })]);
    }

    #[test]
    fn json_array_reads_null_as_empty() {
        let holder: JsonArrayHolder = serde_json::from_str(r#"{"values":null}"#).unwrap();
        assert!(holder.values.is_empty());
    }

    #[test]
    fn json_array_keeps_null_free_form_elements() {
        let holder: JsonArrayHolder = serde_json::from_str(r#"{"values":[null,{"name":"one"}]}"#).unwrap();
        assert_eq!(holder.values, [Value::Null, serde_json::json!({ "name": "one" })]);
    }

    #[derive(serde::Deserialize)]
    struct StringMapArrayHolder {
        #[serde(deserialize_with = "deserialize_json_array_or_string")]
        values: Vec<HashMap<String, String>>,
    }

    #[test]
    fn string_map_array_reads_null_elements_as_empty_maps() {
        // The Agent reads a null in a `[]map[string]string` as a nil map.
        for json in [
            r#"{"values":[null,{"name":"one"}]}"#,
            r#"{"values":"[null,{\"name\":\"one\"}]"}"#,
        ] {
            let holder: StringMapArrayHolder = serde_json::from_str(json).unwrap();
            assert_eq!(holder.values.len(), 2, "{json}");
            assert!(holder.values[0].is_empty(), "{json}");
            assert_eq!(holder.values[1]["name"], "one", "{json}");
        }
    }

    #[test]
    fn collection_shape_fallbacks_are_scoped_to_agent_adapters() {
        use serde_json::json;

        for value in [json!({}), json!({"name": "one"})] {
            let holder: Holder = serde_json::from_value(json!({"list": value})).unwrap();
            assert!(holder.list.is_empty());
        }
        for value in [json!({}), json!("not json"), json!("[")] {
            let holder: JsonArrayHolder = serde_json::from_value(json!({"values": value})).unwrap();
            assert!(holder.values.is_empty());
            let holder: StringMapArrayHolder = serde_json::from_value(json!({"values": value})).unwrap();
            assert!(holder.values.is_empty());
        }
        assert!(serde_json::from_value::<StringMapArrayHolder>(json!({"values": ["invalid"]})).is_err());
    }

    #[derive(Deserialize)]
    struct PrefixEntries(
        #[serde(deserialize_with = "deserialize_metric_prefix_entries")] Vec<serde_json::Map<String, Value>>,
    );

    #[test]
    fn metric_prefix_entries_follow_the_consumer_not_json_string_decoding() {
        use serde_json::json;

        for (value, expected) in [
            (json!({}), json!([])),
            (json!({"prefix": "one"}), json!([{"prefix": "one"}])),
            (json!([{"prefix": "one"}]), json!([{"prefix": "one"}])),
            (json!([null]), json!([{}])),
            (json!("not json"), json!([])),
            (json!(r#"[{"prefix":"one"}]"#), json!([])),
            (json!([{"prefix": "one"}, "invalid"]), json!([])),
            (json!(5), json!([])),
        ] {
            let entries = serde_json::from_value::<PrefixEntries>(value.clone()).unwrap().0;
            assert_eq!(serde_json::to_value(entries).unwrap(), expected, "{value}");
        }
    }

    #[test]
    fn json_array_rejects_a_non_array_encoded_string() {
        assert!(serde_json::from_str::<JsonArrayHolder>(r#"{"values":"{\"name\":\"one\"}"}"#).is_err());
    }
}
