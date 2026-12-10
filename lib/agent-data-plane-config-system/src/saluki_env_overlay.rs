//! Reads Saluki-only configuration keys from the environment into the nested `SalukiOnly` shape.
//!
//! Unlike the Datadog reader's generated name table, this reader discovers paths from `SalukiOnly`.
//! Environment names use `DD_` followed by the uppercase path with dots replaced by underscores.

use std::sync::OnceLock;

use datadog_agent_config::env_reader::apply_env_at_path_vars;
use datadog_agent_config::EnvDecode;
use serde::de::value::{Error as ValueError, SeqDeserializer, StrDeserializer, UnitDeserializer};
use serde::de::{
    DeserializeSeed, Deserializer, EnumAccess, IntoDeserializer, MapAccess, SeqAccess, VariantAccess, Visitor,
};
use serde::Deserialize;
use serde_json::Value;

use crate::saluki_only::{SalukiOnly, JSON_ARRAY_OR_SINGLE_STRING_MARKER, JSON_SEQUENCE_MARKER};

// ─────────────────────────────────────────────────────────────────────────────
// Path discovery: the canonical leaf paths, read off `SalukiOnly` itself.
//
// `discover_leaf_specs` drives `SalukiOnly::deserialize` with `PathRecorder` to record each leaf's
// path and decoder. It supplies placeholder values and visits `Option<T>` as `Some(T)` to discover
// fields in optional structs.
//
// The one trap: some leaf types are scalar-like but their serde form is not a plain scalar
// (`DurationString` and `ByteSize` deserialize through `deserialize_any`). The recorder must treat
// those as leaves; descending into them would invent bogus segments. Everything that is not a
// struct is therefore a leaf, which lands those types correctly without naming them.
// ─────────────────────────────────────────────────────────────────────────────

/// Saluki-only leaves that the environment never supplies.
///
/// The Agent doesn't bind these keys to an environment variable, so it ignores one set by name. ADP matches that:
/// reading a variable the Agent ignores could change a setting that only ADP sees. The configuration file and the
/// Agent stream still supply them.
const NOT_READ_FROM_ENVIRONMENT: &[&str] = &["apm_config.api_key"];

/// Reads Saluki-only settings from explicit environment variable name/value pairs.
///
/// Names use `DD_` followed by the uppercase path joined with underscores. When `overwrite` is
/// false, existing values take precedence.
///
/// # Errors
///
/// Returns a message when an environment value is malformed for its leaf's decode strategy.
pub(crate) fn apply_env_vars(base: &mut Value, vars: &[(String, String)], overwrite: bool) -> Result<(), String> {
    apply_each_leaf(|name, segments, decode| {
        apply_env_at_path_vars(base, vars.iter().cloned(), &[name], segments, decode, overwrite)
    })
}

/// Calls `apply` with the environment variable name, the nested path and the decode strategy of
/// every Saluki-only leaf, stopping at the first error.
fn apply_each_leaf(mut apply: impl FnMut(&str, &[&str], EnvDecode) -> Result<(), String>) -> Result<(), String> {
    for (path, decode) in leaf_specs() {
        if NOT_READ_FROM_ENVIRONMENT.contains(&path.join(".").as_str()) {
            continue;
        }
        let name = format!("DD_{}", path.join("_").to_uppercase());
        let segments: Vec<&str> = path.iter().map(String::as_str).collect();
        apply(&name, &segments, *decode)?;
    }
    Ok(())
}

/// The nested path of every `SalukiOnly` leaf.
///
/// The Agent-stream merge uses these alongside the Datadog leaf paths to distinguish a schema
/// section from a leaf when deciding whether to descend or replace wholesale.
pub(crate) fn leaf_paths() -> impl Iterator<Item = &'static [String]> {
    leaf_specs().iter().map(|(path, _)| path.as_slice())
}

/// The canonical leaf paths of `SalukiOnly` paired with each leaf's environment decode strategy,
/// discovered once and cached (they are fixed at compile time).
fn leaf_specs() -> &'static [(Vec<String>, EnvDecode)] {
    static SPECS: OnceLock<Vec<(Vec<String>, EnvDecode)>> = OnceLock::new();
    SPECS.get_or_init(discover_leaf_specs)
}

/// Discovers `SalukiOnly`'s leaf paths by driving its derived `Deserialize` with the recorder.
///
/// # Panics
///
/// Panics if a field cannot deserialize the recorder's placeholder value.
fn discover_leaf_specs() -> Vec<(Vec<String>, EnvDecode)> {
    let mut ctx = DiscoverCtx { out: Vec::new() };
    let recorder = PathRecorder {
        path: Vec::new(),
        ctx: &mut ctx,
    };
    if let Err(error) = SalukiOnly::deserialize(recorder) {
        panic!("SalukiOnly leaf-path discovery failed: {error}");
    }
    ctx.out
}

struct DiscoverCtx {
    out: Vec<(Vec<String>, EnvDecode)>,
}
struct PathRecorder<'c> {
    path: Vec<String>,
    ctx: &'c mut DiscoverCtx,
}

impl PathRecorder<'_> {
    fn record_leaf(&mut self, decode: EnvDecode) {
        self.ctx.out.push((std::mem::take(&mut self.path), decode));
    }
}

// Saluki-only numbers and sequences use the `EnvDecode` decimal and whitespace grammars rather than
// the Agent casts, because these keys have no Agent counterpart to match.
//
// `PathRecorder` records a leaf at every scalar (and scalar-like) method, descends at `option` and
// `newtype_struct`, and recurses at `struct`. The visited value is thrown away, so each leaf feeds
// the visitor a throwaway of the right shape purely to let deserialization complete. Integers feed
// `1` rather than `0` because a `NonZero` leaf rejects zero, which would abort discovery. `deserialize_any`
// is a leaf: it is where `DurationString` and `ByteSize` land. A fieldless (unit-variant) `enum` is
// also a leaf, recorded as `RawString` since its environment and JSON forms are both a plain string.
// `tuple`, `tuple_struct`, and enum variants carrying data return an error.
macro_rules! record_scalar {
    ($method:ident, $visit:ident, $dummy:expr, $decode:expr) => {
        fn $method<V>(mut self, visitor: V) -> Result<V::Value, Self::Error>
        where
            V: Visitor<'de>,
        {
            self.record_leaf($decode);
            visitor.$visit($dummy)
        }
    };
}

impl<'de> Deserializer<'de> for PathRecorder<'_> {
    type Error = ValueError;

    record_scalar!(deserialize_bool, visit_bool, false, EnvDecode::Bool);
    record_scalar!(deserialize_i8, visit_i8, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_i16, visit_i16, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_i32, visit_i32, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_i64, visit_i64, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_i128, visit_i128, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_u8, visit_u8, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_u16, visit_u16, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_u32, visit_u32, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_u64, visit_u64, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_u128, visit_u128, 1, EnvDecode::DecimalInteger);
    record_scalar!(deserialize_f32, visit_f32, 0.0, EnvDecode::DecimalFloat);
    record_scalar!(deserialize_f64, visit_f64, 0.0, EnvDecode::DecimalFloat);
    record_scalar!(deserialize_char, visit_char, '\0', EnvDecode::RawString);
    record_scalar!(deserialize_str, visit_str, "", EnvDecode::RawString);
    record_scalar!(deserialize_string, visit_str, "", EnvDecode::RawString);
    record_scalar!(deserialize_bytes, visit_bytes, b"", EnvDecode::RawString);
    record_scalar!(deserialize_byte_buf, visit_bytes, b"", EnvDecode::RawString);

    fn deserialize_unit<V>(mut self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.record_leaf(EnvDecode::RawString);
        visitor.visit_unit()
    }

    fn deserialize_any<V>(mut self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // `DurationString` and `ByteSize` land here; both accept a raw string, so the environment
        // value is carried through verbatim for the leaf's own `deserialize_any` to interpret. Use
        // a non-zero throwaway so constrained byte-size fields can complete discovery.
        self.record_leaf(EnvDecode::RawString);
        visitor.visit_u64(1)
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V>(mut self, name: &'static str, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        let decode = match name {
            JSON_SEQUENCE_MARKER => EnvDecode::JsonValue,
            JSON_ARRAY_OR_SINGLE_STRING_MARKER => EnvDecode::JsonArrayOrSingleString,
            _ => return visitor.visit_newtype_struct(self),
        };
        self.record_leaf(decode);
        let empty = SeqDeserializer::<_, ValueError>::new(std::iter::empty::<UnitDeserializer<ValueError>>());
        visitor.visit_newtype_struct(empty)
    }

    fn deserialize_unit_struct<V>(mut self, _name: &'static str, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.record_leaf(EnvDecode::RawString);
        visitor.visit_unit()
    }

    fn deserialize_seq<V>(mut self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.record_leaf(EnvDecode::WhitespaceList);
        visitor.visit_seq(EmptyAccess)
    }

    fn deserialize_map<V>(mut self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.record_leaf(EnvDecode::JsonValue);
        visitor.visit_map(EmptyAccess)
    }

    fn deserialize_tuple<V>(self, _len: usize, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(unsupported("tuple"))
    }

    fn deserialize_tuple_struct<V>(self, _name: &'static str, _len: usize, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(unsupported("tuple struct"))
    }

    fn deserialize_enum<V>(
        mut self, _name: &'static str, variants: &'static [&'static str], visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        // A fieldless enum is a leaf: its environment and JSON forms are both the variant's plain
        // string spelling. Which variant is fed to the visitor does not matter; the recorder
        // discards the result once the leaf is noted.
        self.record_leaf(EnvDecode::RawString);
        let variant = variants.first().copied().unwrap_or_default();
        visitor.visit_enum(UnitVariantAccess { variant })
    }

    fn deserialize_struct<V>(
        self, _name: &'static str, fields: &'static [&'static str], visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_map(StructWalker {
            fields,
            index: 0,
            base: self.path,
            ctx: self.ctx,
        })
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_str("")
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_unit()
    }
}

fn unsupported(kind: &str) -> ValueError {
    serde::de::Error::custom(format!("SalukiOnly env tracer does not support {kind} leaves"))
}

/// Feeds a fixed variant name to a fieldless-enum visitor during leaf discovery.
///
/// Only unit variants are supported. A variant carrying data would need its own path recording, so
/// those forms return an error instead of guessing.
struct UnitVariantAccess {
    variant: &'static str,
}

impl<'de> EnumAccess<'de> for UnitVariantAccess {
    type Error = ValueError;
    type Variant = Self;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let key: StrDeserializer<'_, ValueError> = self.variant.into_deserializer();
        let value = seed.deserialize(key)?;
        Ok((value, self))
    }
}

impl<'de> VariantAccess<'de> for UnitVariantAccess {
    type Error = ValueError;

    fn unit_variant(self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn newtype_variant_seed<T>(self, _seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        Err(unsupported("enum newtype variant"))
    }

    fn tuple_variant<V>(self, _len: usize, _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(unsupported("enum tuple variant"))
    }

    fn struct_variant<V>(self, _fields: &'static [&'static str], _visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        Err(unsupported("enum struct variant"))
    }
}

/// Feeds every field name to the derived struct visitor in turn, so serde requests each field's
/// value and the recorder sees every leaf.
struct StructWalker<'c> {
    fields: &'static [&'static str],
    index: usize,
    base: Vec<String>,
    ctx: &'c mut DiscoverCtx,
}

impl<'de> MapAccess<'de> for StructWalker<'_> {
    type Error = ValueError;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        if self.index >= self.fields.len() {
            return Ok(None);
        }
        let name = self.fields[self.index];
        let key: StrDeserializer<'_, ValueError> = name.into_deserializer();
        seed.deserialize(key).map(Some)
    }

    fn next_value_seed<Vs>(&mut self, seed: Vs) -> Result<Vs::Value, Self::Error>
    where
        Vs: DeserializeSeed<'de>,
    {
        let field = self.fields[self.index];
        self.index += 1;

        let mut path = self.base.clone();
        path.push(field.to_string());
        seed.deserialize(PathRecorder {
            path,
            ctx: &mut *self.ctx,
        })
    }
}

/// An empty sequence and map, supplied to the visitor for `Vec` and map leaves, which are recorded
/// but not descended into.
struct EmptyAccess;

impl<'de> SeqAccess<'de> for EmptyAccess {
    type Error = ValueError;

    fn next_element_seed<T>(&mut self, _seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        Ok(None)
    }
}

impl<'de> MapAccess<'de> for EmptyAccess {
    type Error = ValueError;

    fn next_key_seed<K>(&mut self, _seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        Ok(None)
    }

    fn next_value_seed<Vs>(&mut self, _seed: Vs) -> Result<Vs::Value, Self::Error>
    where
        Vs: DeserializeSeed<'de>,
    {
        unreachable!("next_value_seed is never called: next_key_seed always returns None")
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn has_path(segments: &[&str]) -> bool {
        leaf_specs()
            .iter()
            .any(|(p, _)| p.iter().map(String::as_str).eq(segments.iter().copied()))
    }

    #[test]
    fn tracer_descends_through_optional_struct() {
        assert!(has_path(&["ottl_filter_config", "error_mode"]));
        assert!(has_path(&["ottl_filter_config", "traces", "span"]));
    }

    #[test]
    fn the_ottl_lists_decode_as_a_json_array_or_a_single_string() {
        for path in [
            ["ottl_filter_config", "traces", "span"].as_slice(),
            ["ottl_transform_config", "trace_statements"].as_slice(),
        ] {
            let decode = leaf_specs()
                .iter()
                .find(|(p, _)| p.iter().map(String::as_str).eq(path.iter().copied()))
                .map(|(_, decode)| *decode);
            assert_eq!(decode, Some(EnvDecode::JsonArrayOrSingleString), "{path:?}");
        }
    }

    fn assert_unsplit_leaf(field: &str) {
        assert!(has_path(&[field]));
        assert!(
            !leaf_specs()
                .iter()
                .any(|(path, _)| path.len() > 1 && path.first().map(String::as_str) == Some(field)),
            "scalar-like leaf split into sub-fields: {field}",
        );
    }

    #[test]
    fn duration_string_is_a_leaf() {
        assert_unsplit_leaf("aggregate_flush_interval");
    }

    #[test]
    fn byte_size_is_a_leaf() {
        assert_unsplit_leaf("memory_limit");
    }

    #[test]
    fn a_top_level_key_deserializes_from_its_own_name() {
        let v = json!({ "aggregate_context_limit": 250000 });
        let parsed: SalukiOnly = serde_json::from_value(v).expect("deserializes");
        assert_eq!(parsed.aggregate_context_limit, Some(250000));
    }

    #[test]
    fn a_nested_key_deserializes_from_its_canonical_path() {
        let v = json!({ "data_plane": { "standalone_mode": true, "checks": { "enabled": true } } });
        let parsed: SalukiOnly = serde_json::from_value(v).expect("deserializes");
        assert_eq!(parsed.data_plane.standalone_mode, Some(true));
        assert_eq!(parsed.data_plane.checks.enabled, Some(true));
    }

    #[test]
    fn the_environment_does_not_supply_a_leaf_the_agent_ignores_there() {
        let vars = vec![
            ("DD_APM_CONFIG_API_KEY".to_string(), "env-apm-key".to_string()),
            ("DD_APM_CONFIG_MAX_RESOURCE_LEN".to_string(), "1234".to_string()),
        ];
        let mut base = json!({});

        apply_env_vars(&mut base, &vars, true).expect("the variables decode");

        // The path stays a leaf, so the Agent stream and the file still reach it.
        assert!(has_path(&["apm_config", "api_key"]));
        assert_eq!(base, json!({ "apm_config": { "max_resource_len": 1234 } }));
    }

    /// Documented nested keys need a `SalukiOnly` leaf so environment path discovery can reach them.
    #[test]
    fn every_nested_inventory_key_is_a_leaf() {
        let missing: Vec<&str> = datadog_agent_config_overlay_model::saluki_keys::SALUKI_KEYS
            .iter()
            .map(|key| key.yaml_path)
            .filter(|path| path.contains('.'))
            .filter(|path| !has_path(&path.split('.').collect::<Vec<_>>()))
            .collect();

        assert!(
            missing.is_empty(),
            "nested Saluki-only key(s) have no `SalukiOnly` field, so no environment variable \
             reaches them: {missing:?}",
        );
    }
}
