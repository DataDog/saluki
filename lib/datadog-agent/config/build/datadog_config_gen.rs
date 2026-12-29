//! Build-time codegen for the typed Datadog configuration deserializer.
//!
//! Projects the Datadog Agent schema down to the keys the overlay marks `support: full` or
//! `support: partial`, preserving the YAML nesting, and hands that pruned JSON Schema to `typify`
//! to generate the nested `DatadogConfiguration` struct tree.
//!
//! The overlay decides *which* keys appear; `typify` decides *how* the Rust types are shaped. We
//! deliberately do not rewrite schema types here (for example, the schema types ports as `number`,
//! so they surface as `f64`); semantic refinement belongs in the downstream translator, not in this
//! faithful mirror of the vendored schema.
//!
//! The one exception is `format: duration`: those leaves are retyped to `std::time::Duration` with a
//! deserializer that accepts either nanoseconds or a Go duration string, because the schema encodes
//! a duration inconsistently (a `number` typed key with a Go-duration-string default) and typify
//! cannot render it faithfully. Parsing the duration once, at the deserialization boundary, keeps a
//! bare number from reaching the translator as an ambiguous unit.
//!
//! List fields also get shape-tolerant decoders. String lists accept the Agent's scalar forms, and
//! free-form object arrays accept either sequences or JSON-encoded strings. Handling these shapes at
//! the deserialization boundary keeps downstream types consistent; see `listize` and
//! `crate::list_de`.
//!
//! A few keys keep their value as written, as a `serde_json::Value`, because the Agent decodes them
//! only when the feature that uses them runs. Their translator decodes them. See `keep_raw`.
//!
//! Scalar leaves get the Agent's own type coercion for the same reason: the Agent reads every
//! setting through a cast against its declared type, so each leaf must accept the spellings that
//! cast accepts. See `permissivize` and `crate::cast_de`.
//!
//! Leaves with a `platform_default` (a value per platform key instead of one `default`) get a default
//! function that picks its value when the process runs, the way the Agent does, through
//! `crate::platform_default::resolve`. Resolving at runtime rather than with build-time `cfg` keeps
//! the checked-in output identical whichever host generated it. See `platformize`.
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use datadog_agent_config_overlay_model::schema_gen::{FieldInfo, FieldType};
use datadog_agent_config_overlay_model::{KnownEntry, SchemaOverlay};
use indexmap::IndexMap;
use serde_json::{Map, Value};
use syn::visit_mut::{self, VisitMut};
use syn::{parse_quote, Attribute, Item, Meta};
use typify::{TypeSpace, TypeSpaceSettings};

/// JSON Schema keywords copied verbatim from a leaf setting node into the pruned schema. Everything
/// else (`node_type`, `env_vars`, `tags`, `visibility`, ...) is Datadog-specific and ignored.
const LEAF_KEYWORDS: &[&str] = &[
    "type",
    "default",
    "items",
    "additionalProperties",
    "description",
    "enum",
];

/// The platform keys a `platform_default` mapping may use (the Agent's schema lint `VALID_PLATFORM_KEYS`).
const PLATFORM_KEYS: &[&str] = &["aix", "container", "darwin", "fargate", "linux", "other", "windows"];

/// A leaf's `platform_default`: its schema type and the value declared for each platform key.
struct PlatformDefault {
    ty: String,
    values: BTreeMap<String, Value>,
}

pub fn generate(
    overlay: &SchemaOverlay, composed_schema: &Value, schema_map: &IndexMap<String, FieldInfo>, manifest_dir: &Path,
) {
    let supported = supported_keys(overlay);

    let properties = composed_schema
        .get("properties")
        .and_then(Value::as_object)
        .expect("schema root must have a 'properties' mapping");

    // `durations` maps each duration leaf's full dotted path to its default in nanoseconds. Keying by
    // path (not bare field name) lets `durationize` navigate to the one leaf a path names, so two
    // like-named duration leaves in different sections never collide.
    let mut durations: BTreeMap<String, u64> = BTreeMap::new();
    // `platform_defaults` maps each `platform_default` leaf's full dotted path to its per-platform
    // values, keyed by path for the same reason as `durations`.
    let mut platform_defaults: BTreeMap<String, PlatformDefault> = BTreeMap::new();
    let pruned_properties = prune(
        properties,
        "",
        &supported,
        schema_map,
        &mut durations,
        &mut platform_defaults,
    );

    let mut root = Map::new();
    root.insert(
        "$schema".into(),
        Value::String("http://json-schema.org/draft-07/schema#".into()),
    );
    root.insert("title".into(), Value::String("DatadogConfiguration".into()));
    root.insert("type".into(), Value::String("object".into()));
    root.insert("properties".into(), Value::Object(pruned_properties));
    let pruned_schema = Value::Object(root);

    // The dotted path of each key with `saturate_integer`.
    let saturating: BTreeSet<String> = overlay
        .inventory
        .iter()
        .filter(|(_, entry)| entry.saturates_integer())
        .map(|(key, _)| key.clone())
        .collect();

    let body = render(pruned_schema, &durations, &platform_defaults, &saturating);

    let mut out = String::new();
    out.push_str("// @generated by build.rs from core_schema.yaml + schema_overlay.yaml — DO NOT EDIT\n");
    out.push_str("// Regenerate by running `cargo build -p datadog-agent-config`.\n");
    out.push_str("#![allow(clippy::all, dead_code, unused)]\n\n");
    out.push_str("// Including the schema documentation here is noisy and causes issues with doc lints.\n");
    out.push_str("#![allow(missing_docs)]\n\n");
    out.push_str(&body);

    let path = manifest_dir.join("src/generated/datadog_configuration.rs");
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    if existing != out {
        std::fs::write(&path, out).unwrap_or_else(|e| panic!("cannot write {}: {}", path.display(), e));
    }
}

/// Collect the dotted paths of every `support: full` / `support: partial` overlay entry.
fn supported_keys(overlay: &SchemaOverlay) -> HashSet<String> {
    overlay
        .inventory
        .iter()
        .filter(|(_, entry)| matches!(entry, KnownEntry::Full(_) | KnownEntry::Partial(_)))
        .map(|(key, _)| key.clone())
        .collect()
}

/// Recursively project the schema's `properties` onto the supported key set.
///
/// Section nodes are kept only when they contain at least one supported descendant. Leaf settings
/// are kept only when their dotted path is supported, carrying just the JSON Schema keywords typify
/// understands.
fn prune(
    properties: &Map<String, Value>, prefix: &str, supported: &HashSet<String>,
    schema_map: &IndexMap<String, FieldInfo>, durations: &mut BTreeMap<String, u64>,
    platform_defaults: &mut BTreeMap<String, PlatformDefault>,
) -> Map<String, Value> {
    let mut out = Map::new();

    for (name, node) in properties {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };

        // A `setting` is a leaf even when it describes its object value with `properties`.
        let is_setting = node.get("node_type").and_then(Value::as_str) == Some("setting");
        if let Some(child_props) = node
            .get("properties")
            .and_then(Value::as_object)
            .filter(|_| !is_setting)
        {
            let pruned_children = prune(child_props, &path, supported, schema_map, durations, platform_defaults);
            if pruned_children.is_empty() {
                continue;
            }

            let mut section = Map::new();
            section.insert(
                "type".into(),
                node.get("type")
                    .cloned()
                    .unwrap_or_else(|| Value::String("object".into())),
            );
            if let Some(description) = node.get("description") {
                section.insert("description".into(), description.clone());
            }
            section.insert("properties".into(), Value::Object(pruned_children));
            out.insert(name.clone(), Value::Object(section));
        } else if supported.contains(&path) {
            let is_duration = schema_map
                .get(&path)
                .is_some_and(|info| matches!(info.value_type, FieldType::Duration));

            let platform_default = node.get("platform_default");

            let mut leaf = Map::new();
            if is_duration {
                assert!(
                    platform_default.is_none(),
                    "duration key `{path}` has a `platform_default`, which codegen does not support"
                );
                // Hand typify a plain integer with a nanosecond default so it emits a non-optional
                // field it can render (it cannot coerce the schema's Go-duration string default into
                // a number). `durationize` later rewrites the field to `std::time::Duration` with a
                // duration-aware deserializer, and the real default is parsed from the schema string
                // to nanoseconds at build time.
                let nanos = duration_default_nanos(schema_map.get(&path), &path);
                durations.insert(path.clone(), nanos);
                leaf.insert("type".into(), Value::String("integer".into()));
                leaf.insert("default".into(), Value::from(nanos));
            } else {
                for keyword in LEAF_KEYWORDS {
                    if let Some(value) = node.get(*keyword) {
                        leaf.insert((*keyword).to_string(), value.clone());
                    }
                }
                // An `enum` on list items only drives the Agent's schema validation, which reports an invalid
                // item as a Health Platform issue. The Agent's list getters still return every item as
                // written, so the items keep their plain type here, and the consumer decides what to do with a
                // value outside the set. See `strip_item_enum`.
                if let Some(items) = leaf.get_mut("items") {
                    strip_item_enum(items);
                }
                // A raw key keeps its value as written and its translator decodes it, so typify never needs the
                // shape of its items. See `keep_raw`.
                if RAW_KEYS.iter().any(|(raw, _)| *raw == path) {
                    leaf.remove("items");
                }
                if let Some(platform_default) = platform_default {
                    let parsed = parse_platform_default(node, platform_default, &path);
                    // Hand typify the type's zero value so it emits a non-optional field with a bare
                    // `#[serde(default)]` and no named default function; `platformize` later points
                    // the field at the matching `platform_defaults` function.
                    leaf.insert("default".into(), zero_value(&parsed.ty, &path));
                    platform_defaults.insert(path.clone(), parsed);
                }
            }
            out.insert(name.clone(), Value::Object(leaf));
        }
    }

    out
}

/// Removes the `enum` keyword from a list leaf's `items` schema.
///
/// With an `enum`, typify gives each item a closed Rust enum, and an item outside the set fails the whole load.
/// The Agent reads such a list with `GetStringSlice`, which keeps every item, so the item type stays open.
fn strip_item_enum(items: &mut Value) {
    if let Some(items) = items.as_object_mut() {
        items.remove("enum");
    }
}

/// Parses a duration leaf's schema default into nanoseconds, or `0` when the schema omits one.
///
/// Schema duration defaults are JSON string literals such as `"10s"` (mirroring the classifier's
/// `schema_default_expr`). A default that cannot be parsed is a schema bug, so it fails the build
/// here rather than surfacing at runtime.
fn duration_default_nanos(info: Option<&FieldInfo>, path: &str) -> u64 {
    let Some(default) = info.and_then(|info| info.default.as_ref()) else {
        return 0;
    };
    let default_value: Value =
        serde_json::from_str(default).unwrap_or_else(|e| panic!("duration default for '{path}' must be JSON: {e}"));
    let default_str = default_value
        .as_str()
        .unwrap_or_else(|| panic!("duration default for '{path}' must be a JSON string"));
    go_duration::parse_duration(default_str)
        .unwrap_or_else(|e| panic!("duration default '{default_str}' for '{path}' is invalid: {e}"))
        .as_nanos() as u64
}

/// Run typify over the pruned schema and pretty-print the generated module body.
fn render(
    pruned_schema: Value, durations: &BTreeMap<String, u64>, platform_defaults: &BTreeMap<String, PlatformDefault>,
    saturating: &BTreeSet<String>,
) -> String {
    let root_schema: schemars::schema::RootSchema =
        serde_json::from_value(pruned_schema).expect("pruned schema is not a valid JSON Schema document");

    let mut settings = TypeSpaceSettings::default();
    settings.with_struct_builder(false);

    let mut type_space = TypeSpace::new(&settings);
    type_space
        .add_root_schema(root_schema)
        .expect("typify failed to generate types from the pruned schema");

    let mut file = syn::parse2::<syn::File>(type_space.to_stream())
        .expect("typify produced a token stream that is not a valid Rust file");

    for item in &mut file.items {
        strip_docs_in_item(item);
    }

    // Shorten typify's fully-qualified prelude paths (`::std::option::Option` -> `Option`, etc.) so
    // the data model reads cleanly. The serde derive paths and the boilerplate `error` module's
    // `::std::fmt`/`Cow` paths are left untouched (shortening `::std::fmt::Result` would collide
    // with the prelude `Result`).
    let mut shortener = PathShortener::default();
    shortener.visit_file_mut(&mut file);

    materialize_sections(&mut file);
    listize(&mut file);
    strip_section_prefixes(&mut file);
    durationize(&mut file, durations);
    keep_raw(&mut file);
    platformize(&mut file, platform_defaults);
    permissivize(&mut file, saturating);

    let rendered = blank_lines_between_fields(&prettyplease::unparse(&file));
    let rendered = blank_lines_between_items(&rendered);

    let mut body = String::new();
    if shortener.needs_hashmap {
        body.push_str("use std::collections::HashMap;\n\n");
    }
    body.push_str(&rendered);
    body.push_str(&duration_defaults_module(durations));
    body.push_str(&platform_defaults_module(platform_defaults));
    body
}

/// Retype every duration leaf to `std::time::Duration` and give it a duration-aware deserializer.
///
/// typify emitted these as integer fields (see `prune`); here we swap the type and replace their
/// serde attributes with a `deserialize_with` that accepts nanoseconds or a Go duration string, plus
/// a `default` pointing at the matching `duration_defaults` function. We also rewrite the field's
/// value in each generated `Default` implementation, which otherwise assigns the integer default
/// typify computed (a type mismatch once the field is a `Duration`).
///
/// Each duration is located by its full dotted path, navigating section structs from the root, so a
/// duration leaf is never confused with a like-named leaf in another section. Runs after
/// `strip_section_prefixes`, so section structs already carry their bare names.
fn durationize(file: &mut syn::File, durations: &BTreeMap<String, u64>) {
    if durations.is_empty() {
        return;
    }

    let struct_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(s) => Some(s.ident.to_string()),
            _ => None,
        })
        .collect();

    // Owning struct name -> { leaf field name -> default fn name }, consumed by the Default-impl
    // rewrite below so it only touches the exact duration fields of each struct.
    let mut defaults_by_struct: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

    for path in durations.keys() {
        let (owner_struct, leaf_field) = resolve_owner_and_leaf(file, &struct_names, path);
        let default_path = format!("duration_defaults::{}", default_fn_name(path));
        let field = find_field_mut(file, &owner_struct, &leaf_field)
            .unwrap_or_else(|| panic!("duration key `{path}` resolves to unknown field `{owner_struct}.{leaf_field}`"));
        field.ty = parse_quote!(std::time::Duration);
        field.attrs.retain(|attr| !attr.path().is_ident("serde"));
        field.attrs.push(parse_quote!(
            #[serde(default = #default_path, deserialize_with = "crate::duration_de::deserialize_go_duration")]
        ));
        defaults_by_struct
            .entry(owner_struct)
            .or_default()
            .insert(leaf_field, default_path);
    }

    DefaultInit {
        defaults_by_struct: &defaults_by_struct,
        current: None,
    }
    .visit_file_mut(file);
}

/// Keys whose value reaches the translator as written: a sequence, a map, a string, or any other JSON
/// value, each with the `EnvDecode` variant that reads its environment value.
///
/// The Agent's consumer of each of these keys decodes a string value when it reads the key, not when
/// it loads the configuration, and only when the feature that uses the key runs. Decoding it here
/// would reject a configuration that the Agent runs with.
///
/// - `logs_config.processing_rules` has a list default. The Agent decodes its environment value only
///   when it's a JSON array, and keeps any other value as a string.
/// - `logs_config.tag_filters` has a map default and `env_parser: json`. The Agent decodes its
///   environment value as a JSON object, and reads any other value as an empty map.
/// - `apm_config.span_derived_primary_tags` has a list default and `env_parser: json`. The trace-agent reads it as a
///   string list only in a serverless context. The Agent decodes its environment value as a JSON array, and reads any
///   other value as an empty list. It keeps a file value as written, so a deployment outside that context runs with any
///   value.
/// - `apm_config.mode` is a string, and ADP drops a value of another type with a warning. Reading it as a string would
///   fail the load on a list or a map.
/// - `otelcollector.gateway.mode` is a boolean, and ADP reads a value that isn't a boolean as `false` with a warning.
///   Casting it here would fail the load, and so stop ADP at startup, on a value like `disabled`.
pub(crate) const RAW_KEYS: &[(&str, &str)] = &[
    ("logs_config.processing_rules", "EnvDecode::JsonArrayOrRawString"),
    ("logs_config.tag_filters", "EnvDecode::JsonObjectOrEmpty"),
    ("apm_config.span_derived_primary_tags", "EnvDecode::JsonArrayOrEmpty"),
    ("apm_config.mode", "EnvDecode::RawString"),
    ("otelcollector.gateway.mode", "EnvDecode::RawString"),
];

/// Retype every key in [`RAW_KEYS`] to `serde_json::Value`, with no decoder.
///
/// This replaces the decoder that `listize` gives an object array. A missing value is `null`. Runs
/// after `strip_section_prefixes`, so section structs already carry their bare names.
fn keep_raw(file: &mut syn::File) {
    let struct_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(s) => Some(s.ident.to_string()),
            _ => None,
        })
        .collect();

    for (path, _) in RAW_KEYS {
        let (owner_struct, leaf_field) = resolve_owner_and_leaf(file, &struct_names, path);
        let field = find_field_mut(file, &owner_struct, &leaf_field)
            .unwrap_or_else(|| panic!("raw key `{path}` resolves to unknown field `{owner_struct}.{leaf_field}`"));
        field.ty = parse_quote!(::serde_json::Value);
        field.attrs.retain(|attr| !attr.path().is_ident("serde"));
        field.attrs.push(parse_quote!(
            #[serde(default, skip_serializing_if = "::serde_json::Value::is_null")]
        ));
    }
}

/// The `duration_defaults` / `platform_defaults` function name for a dotted key: its path with `.`
/// replaced by `_`, so nested leaves get distinct, path-derived default functions.
fn default_fn_name(path: &str) -> String {
    path.replace('.', "_")
}

/// Rewrites field values in each generated `Default` implementation to call a default function
/// (`duration_defaults::...` or `platform_defaults::...`), keeping the `Default` implementation
/// consistent with the serde default.
///
/// The rewrite is scoped per struct: `visit_item_impl_mut` records which struct is being
/// constructed, so a field is only rewritten inside its own struct, never in a like-named field of
/// another struct.
struct DefaultInit<'a> {
    /// Owning struct name -> { field name -> default-function path }.
    defaults_by_struct: &'a BTreeMap<String, BTreeMap<String, String>>,
    /// The struct whose `Default` implementation is currently being visited, if any.
    current: Option<String>,
}

impl VisitMut for DefaultInit<'_> {
    fn visit_item_impl_mut(&mut self, node: &mut syn::ItemImpl) {
        let previous = std::mem::replace(&mut self.current, default_impl_target(node));
        visit_mut::visit_item_impl_mut(self, node);
        self.current = previous;
    }

    fn visit_expr_struct_mut(&mut self, node: &mut syn::ExprStruct) {
        visit_mut::visit_expr_struct_mut(self, node);
        let Some(current) = &self.current else { return };
        let Some(fields) = self.defaults_by_struct.get(current) else {
            return;
        };
        for field in &mut node.fields {
            let syn::Member::Named(ident) = &field.member else {
                continue;
            };
            if let Some(fn_path) = fields.get(&ident.to_string()) {
                let path: syn::Path = syn::parse_str(fn_path).expect("default fn path parses");
                field.expr = parse_quote!(#path());
            }
        }
    }
}

/// If `node` is `impl Default for <Struct>`, return `<Struct>`'s name.
fn default_impl_target(node: &syn::ItemImpl) -> Option<String> {
    let (trait_path, _) = node.trait_.as_ref()?;
    if trait_path.segments.last()?.ident != "Default" {
        return None;
    }
    let syn::Type::Path(tp) = node.self_ty.as_ref() else {
        return None;
    };
    Some(tp.path.segments.last()?.ident.to_string())
}

/// Render the `duration_defaults` module: one function per duration leaf returning its schema
/// default as a `std::time::Duration` built from the nanoseconds computed at build time.
fn duration_defaults_module(durations: &BTreeMap<String, u64>) -> String {
    if durations.is_empty() {
        return String::new();
    }
    let mut module = String::from("\nmod duration_defaults {\n");
    for (path, nanos) in durations {
        let fn_name = default_fn_name(path);
        module.push_str(&format!(
            "    pub(super) fn {fn_name}() -> std::time::Duration {{\n        std::time::Duration::from_nanos({nanos})\n    }}\n"
        ));
    }
    module.push_str("}\n");
    module
}

/// Validates a leaf's `platform_default` mapping and pairs it with the leaf's schema type.
///
/// A mapping codegen cannot faithfully render fails the build: an unknown platform key, a leaf that
/// also declares `default` (which one wins would be ambiguous), or a non-scalar type.
fn parse_platform_default(node: &Value, platform_default: &Value, path: &str) -> PlatformDefault {
    assert!(
        node.get("default").is_none(),
        "key `{path}` declares both `default` and `platform_default`"
    );
    let ty = node
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("key `{path}` with a `platform_default` must declare a string `type`"))
        .to_string();
    let values = platform_default
        .as_object()
        .unwrap_or_else(|| panic!("`platform_default` for `{path}` must be a mapping"));
    let values = values
        .iter()
        .map(|(key, value)| {
            assert!(
                PLATFORM_KEYS.contains(&key.as_str()),
                "`platform_default` for `{path}` has unknown platform key `{key}`; expected one of {PLATFORM_KEYS:?}"
            );
            // Validate the value against the type now, so the module render cannot fail later.
            rust_literal(value, &ty, path);
            (key.clone(), value.clone())
        })
        .collect();
    PlatformDefault { ty, values }
}

/// The zero value of a scalar schema type, which typify renders as a bare `#[serde(default)]`.
fn zero_value(ty: &str, path: &str) -> Value {
    match ty {
        "string" => Value::from(""),
        "integer" => Value::from(0),
        "number" => Value::from(0.0),
        "boolean" => Value::from(false),
        _ => panic!("key `{path}` has a `platform_default` of unsupported type `{ty}`"),
    }
}

/// Renders a `platform_default` value as a Rust expression of the field type typify derives from
/// `ty`.
fn rust_literal(value: &Value, ty: &str, path: &str) -> String {
    let literal = match ty {
        // `{:?}` escapes the string into a valid Rust literal (for example Windows pipe paths).
        "string" => value.as_str().map(|v| format!("{v:?}.to_string()")),
        "integer" => value.as_i64().map(|v| format!("{v}_i64")),
        "number" => value.as_f64().map(|v| format!("{v:?}_f64")),
        "boolean" => value.as_bool().map(|v| v.to_string()),
        _ => panic!("key `{path}` has a `platform_default` of unsupported type `{ty}`"),
    };
    literal.unwrap_or_else(|| panic!("`platform_default` value `{value}` for `{path}` is not a valid `{ty}`"))
}

/// Point every `platform_default` leaf at its `platform_defaults` function.
///
/// typify emitted these leaves with a zero-value default (see `prune`); here we replace their serde
/// attributes with a `default` naming the matching `platform_defaults` function, and rewrite the
/// field's value in the `Default` implementation of the owning struct to call that function too. Like
/// `durationize`, each leaf is located by its full dotted path. Runs before `permissivize`, which
/// appends the field's coercion.
fn platformize(file: &mut syn::File, platform_defaults: &BTreeMap<String, PlatformDefault>) {
    if platform_defaults.is_empty() {
        return;
    }

    let struct_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(s) => Some(s.ident.to_string()),
            _ => None,
        })
        .collect();

    let mut defaults_by_struct: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();

    for path in platform_defaults.keys() {
        let (owner_struct, leaf_field) = resolve_owner_and_leaf(file, &struct_names, path);
        let default_path = format!("platform_defaults::{}", default_fn_name(path));
        let field = find_field_mut(file, &owner_struct, &leaf_field).unwrap_or_else(|| {
            panic!("platform default key `{path}` resolves to unknown field `{owner_struct}.{leaf_field}`")
        });
        field.attrs.retain(|attr| !attr.path().is_ident("serde"));
        field.attrs.push(parse_quote!(#[serde(default = #default_path)]));
        defaults_by_struct
            .entry(owner_struct)
            .or_default()
            .insert(leaf_field, default_path);
    }

    DefaultInit {
        defaults_by_struct: &defaults_by_struct,
        current: None,
    }
    .visit_file_mut(file);
}

/// Render the `platform_defaults` module: one function per `platform_default` leaf that asks
/// `crate::platform_default::resolve` which declared platform key applies and returns its value,
/// or the type's zero value when none does.
fn platform_defaults_module(platform_defaults: &BTreeMap<String, PlatformDefault>) -> String {
    if platform_defaults.is_empty() {
        return String::new();
    }
    let mut module = String::from("\nmod platform_defaults {\n");
    for (path, platform_default) in platform_defaults {
        let fn_name = default_fn_name(path);
        let ret = match platform_default.ty.as_str() {
            "string" => "String",
            "integer" => "i64",
            "number" => "f64",
            "boolean" => "bool",
            ty => unreachable!("`parse_platform_default` rejected type `{ty}`"),
        };
        let declared = platform_default
            .values
            .keys()
            .map(|key| format!("{key:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        module.push_str(&format!(
            "    pub(super) fn {fn_name}() -> {ret} {{\n        match crate::platform_default::resolve(&[{declared}]) {{\n"
        ));
        for (key, value) in &platform_default.values {
            let literal = rust_literal(value, &platform_default.ty, path);
            module.push_str(&format!("            {key:?} => {literal},\n"));
        }
        module.push_str("            _ => Default::default(),\n        }\n    }\n");
    }
    module.push_str("}\n");
    module
}

/// Give list leaves shape-tolerant decoders.
///
/// String lists arrive as a real sequence from a file or the remote Agent stream, but as a single
/// space-separated string from an environment variable (`DD_DOGSTATSD_TAGS="a b"`), so each field
/// must accept both. Map values containing string lists may likewise arrive as either one scalar or
/// a sequence. Object arrays also accept a JSON-encoded string, whether their items stay
/// free-form (`serde_json::Value`) or are typed (`Vec<HashMap<String, String>>`, for example
/// `apm_config.replace_tags`).
///
/// Serde merges multiple attributes, so adding `deserialize_with` preserves the field's defaults
/// and serialization rules.
///
/// Fields are matched by their Rust type. Routing allowlists keep strict string validation: a null
/// item cast to an empty prefix would allow every metric. Runs after `PathShortener`, so prelude
/// types use their short names.
fn listize(file: &mut syn::File) {
    let struct_names = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(s) => Some(s.ident.to_string()),
            _ => None,
        })
        .collect();
    let mut strict_maps: BTreeSet<_> = [
        "experimental.metrics_endpoint_routing.metric_allowlist",
        "experimental.metrics_endpoint_routing.metric_prefix_allowlist",
    ]
    .into_iter()
    .map(|path| resolve_owner_and_leaf(file, &struct_names, path))
    .collect();

    for item in &mut file.items {
        let Item::Struct(s) = item else { continue };
        let syn::Fields::Named(fields) = &mut s.fields else {
            continue;
        };
        for field in &mut fields.named {
            if is_vec_string(&field.ty) {
                field.attrs.push(parse_quote!(
                    #[serde(deserialize_with = "crate::list_de::deserialize_space_separated_or_seq")]
                ));
            } else if is_string_map_vec_string(&field.ty) {
                let deserializer = if strict_maps.remove(&(
                    s.ident.to_string(),
                    field.ident.as_ref().expect("named field").to_string(),
                )) {
                    "crate::list_de::deserialize_strict_string_map_scalar_or_seq"
                } else {
                    "crate::list_de::deserialize_string_map_scalar_or_seq"
                };
                field
                    .attrs
                    .push(parse_quote!(#[serde(deserialize_with = #deserializer)]));
            } else if is_vec_json_value(&field.ty) || is_vec_json_map(&field.ty) || is_vec_string_map(&field.ty) {
                field.attrs.push(parse_quote!(
                    #[serde(deserialize_with = "crate::list_de::deserialize_json_array_or_string")]
                ));
            }
        }
    }
    assert!(strict_maps.is_empty(), "unmatched strict routing maps: {strict_maps:?}");
}

/// Returns whether `ty` is exactly `Vec<String>` (the shape typify emits for a string-list leaf
/// once `PathShortener` has collapsed the prelude paths).
fn is_vec_string(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else { return false };
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    if last.ident != "Vec" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    let Some(syn::GenericArgument::Type(syn::Type::Path(inner))) = args.args.first() else {
        return false;
    };
    inner.path.segments.last().is_some_and(|seg| seg.ident == "String")
}

/// Returns whether `ty` is exactly `Vec<serde_json::Value>`.
fn is_vec_json_value(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else { return false };
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    if last.ident != "Vec" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    let Some(syn::GenericArgument::Type(syn::Type::Path(inner))) = args.args.first() else {
        return false;
    };
    inner.path.segments.iter().any(|segment| segment.ident == "serde_json")
        && inner
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "Value")
}

/// Returns whether `ty` is exactly `Vec<serde_json::Map<String, serde_json::Value>>`.
fn is_vec_json_map(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else { return false };
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    if last.ident != "Vec" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    let Some(syn::GenericArgument::Type(inner)) = args.args.first() else {
        return false;
    };
    is_exact_json_map(inner)
}

/// Returns whether `ty` is exactly `serde_json::Map<String, serde_json::Value>`.
fn is_exact_json_map(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else { return false };
    if !tp.path.segments.iter().any(|segment| segment.ident == "serde_json") {
        return false;
    }
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    if last.ident != "Map" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    let mut args = args.args.iter();
    let Some(syn::GenericArgument::Type(key)) = args.next() else {
        return false;
    };
    let Some(syn::GenericArgument::Type(value)) = args.next() else {
        return false;
    };
    is_string(key)
        && matches!(value, syn::Type::Path(value_path) if value_path.path.segments.iter().any(|segment| segment.ident == "serde_json")
            && value_path.path.segments.last().is_some_and(|segment| segment.ident == "Value"))
}

/// Returns whether `ty` is exactly `HashMap<String, Vec<String>>`.
fn is_string_map_vec_string(ty: &syn::Type) -> bool {
    map_types(ty).is_some_and(|(key, value)| is_string(key) && is_vec_string(value))
}

/// Returns whether `ty` is exactly `HashMap<String, String>`.
fn is_string_map_string(ty: &syn::Type) -> bool {
    map_types(ty).is_some_and(|(key, value)| is_string(key) && is_string(value))
}

/// Returns whether `ty` is exactly `HashMap<String, f64>`.
fn is_string_map_f64(ty: &syn::Type) -> bool {
    map_types(ty).is_some_and(|(key, value)| is_string(key) && is_f64(value))
}

/// Returns whether `ty` is the plain `f64`.
fn is_f64(ty: &syn::Type) -> bool {
    plain_ident(ty).is_some_and(|ident| ident == "f64")
}

/// Returns whether `ty` is a free-form `serde_json::Map`.
fn is_json_map(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else { return false };
    let segments = tp.path.segments.iter().collect::<Vec<_>>();
    segments.len() == 2 && segments[0].ident == "serde_json" && segments[1].ident == "Map"
}

fn map_types(ty: &syn::Type) -> Option<(&syn::Type, &syn::Type)> {
    let syn::Type::Path(tp) = ty else { return None };
    let last = tp.path.segments.last()?;
    if last.ident != "HashMap" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    let mut args = args.args.iter();
    let syn::GenericArgument::Type(key) = args.next()? else {
        return None;
    };
    let syn::GenericArgument::Type(value) = args.next()? else {
        return None;
    };
    Some((key, value))
}

/// Returns whether `ty` is exactly `String`.
fn is_string(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else { return false };
    tp.path.segments.last().is_some_and(|seg| seg.ident == "String")
}

/// Make nested-section fields non-optional with `#[serde(default)]`.
///
/// typify renders each non-required object property as `Option<SectionStruct>`. Every section
/// struct derives `Default`, so dropping the `Option` and defaulting an absent section materializes
/// it (recursively applying leaf defaults). This lets the witness driver navigate sections directly
/// (`config.a.b.leaf`) without unwrapping or synthesizing defaults at the call site; defaults live
/// here, in the data model. Optional scalar leaves (`Option<String>`, etc.) are left untouched.
fn materialize_sections(file: &mut syn::File) {
    for item in &mut file.items {
        let Item::Struct(s) = item else { continue };
        let syn::Fields::Named(fields) = &mut s.fields else {
            continue;
        };
        for field in &mut fields.named {
            let Some(inner) = option_section_inner(&field.ty) else {
                continue;
            };
            field.ty = inner;
            // Replace the field's serde attributes: the original carried
            // `skip_serializing_if = "Option::is_none"`, invalid once the field is no longer an
            // `Option`. A bare `#[serde(default)]` is all a section field needs.
            field.attrs.retain(|attr| !attr.path().is_ident("serde"));
            field.attrs.push(parse_quote!(#[serde(default)]));
        }
    }
}

/// Rename every nested section struct that `typify` names `DatadogConfiguration<Path>` to its bare
/// path name (`DatadogConfigurationApmConfigObfuscation` -> `ApmConfigObfuscation`), leaving the
/// root `DatadogConfiguration` untouched.
///
/// `typify` names a nested type by concatenating the root schema title with the property path. That
/// stutters against the crate name (`datadog_agent_config::DatadogConfiguration...`) and buries the
/// descriptive segments behind `Configuration`. Stripping the prefix leaves the full path (so names
/// stay unique) while reading cleanly at every field and reference site. Runs last, after the
/// passes above navigate the tree by that prefix; downstream detection (`witness_gen`) keys off the
/// set of struct names instead.
fn strip_section_prefixes(file: &mut syn::File) {
    struct Renamer;
    impl VisitMut for Renamer {
        fn visit_ident_mut(&mut self, ident: &mut syn::Ident) {
            let name = ident.to_string();
            if let Some(stripped) = name.strip_prefix("DatadogConfiguration") {
                if !stripped.is_empty() {
                    *ident = syn::Ident::new(stripped, ident.span());
                }
            }
        }
    }
    Renamer.visit_file_mut(file);
}

/// If `ty` is `Option<DatadogConfiguration...>` (a nested section), return the inner section type.
///
/// Runs during `materialize_sections`, before `strip_section_prefixes`, so section types still
/// carry the `DatadogConfiguration` prefix `typify` emits here.
fn option_section_inner(ty: &syn::Type) -> Option<syn::Type> {
    let syn::Type::Path(tp) = ty else { return None };
    let last = tp.path.segments.last()?;
    if last.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    let syn::GenericArgument::Type(inner) = args.args.first()? else {
        return None;
    };
    let syn::Type::Path(inner_path) = inner else {
        return None;
    };
    if inner_path
        .path
        .segments
        .last()?
        .ident
        .to_string()
        .starts_with("DatadogConfiguration")
    {
        Some(inner.clone())
    } else {
        None
    }
}

/// Give each leaf the coercion the Agent applies when it reads the declared type.
///
/// The Agent casts stored values to the accessor's type, including values inside string maps.
/// `crate::cast_de` holds each coercion; this attaches it by the Rust type typify generated.
///
/// Every field is classified, and an unrecognized shape fails the build. A schema change that
/// introduces a new leaf type must then decide how that type coerces instead of silently shipping a
/// leaf that rejects input the Agent accepts. Runs after `durationize` and `listize`, whose
/// leaves carry their own shape-tolerant readers.
///
/// A leaf in `saturating` (the keys with `saturate_integer` in the overlay) uses
/// `cast_de::deserialize_i64_saturating` instead of `deserialize_i64`.
// TODO: a leaf the Agent reads through an accessor of a different type than the schema declares
// cannot be resolved from the schema type alone, and would need per-key overlay metadata. Add it back
// if such a leaf turns up.
fn permissivize(file: &mut syn::File, saturating: &BTreeSet<String>) {
    let struct_names: HashSet<String> = file
        .items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(s) => Some(s.ident.to_string()),
            _ => None,
        })
        .collect();

    // The (owner struct, leaf field) of each saturating key.
    let mut saturating_fields: HashSet<(String, String)> = saturating
        .iter()
        .map(|path| resolve_owner_and_leaf(file, &struct_names, path))
        .collect();

    for item in &mut file.items {
        let Item::Struct(s) = item else { continue };
        let syn::Fields::Named(fields) = &mut s.fields else {
            continue;
        };
        for field in &mut fields.named {
            let name = field.ident.as_ref().expect("a named field has an identifier");
            let kind = leaf_kind(&field.ty, &struct_names);
            let saturates = saturating_fields.remove(&(s.ident.to_string(), name.to_string()));
            assert!(
                !saturates || matches!(kind, LeafKind::Integer),
                "field `{}.{name}` sets `saturate_integer` but is not a plain integer leaf",
                s.ident
            );
            let deserializer = match kind {
                LeafKind::Bool => "crate::cast_de::deserialize_bool",
                LeafKind::Integer if saturates => "crate::cast_de::deserialize_i64_saturating",
                LeafKind::Integer => "crate::cast_de::deserialize_i64",
                LeafKind::Number => "crate::cast_de::deserialize_f64",
                LeafKind::Text => "crate::cast_de::deserialize_string",
                LeafKind::StringMap => "crate::cast_de::deserialize_string_map",
                LeafKind::NumberMap => "crate::cast_de::deserialize_number_map",
                LeafKind::JsonMap => "crate::cast_de::deserialize_map_or_json_string",
                LeafKind::OptionalText => "crate::cast_de::deserialize_optional_string",
                LeafKind::OptionalInteger => "crate::cast_de::deserialize_optional_i64",
                LeafKind::Exempt => continue,
                LeafKind::Unknown => panic!(
                    "field `{}.{name}` has no declared coercion; classify its type in `leaf_kind` and \
                     give that type a coercion in `crate::cast_de`",
                    s.ident
                ),
            };
            field
                .attrs
                .push(parse_quote!(#[serde(deserialize_with = #deserializer)]));
        }
    }
    assert!(
        saturating_fields.is_empty(),
        "`saturate_integer` keys did not resolve to a field: {saturating_fields:?}"
    );
}

/// How one generated field accepts input.
enum LeafKind {
    Bool,
    Integer,
    Number,
    Text,
    StringMap,
    NumberMap,
    JsonMap,
    OptionalText,
    OptionalInteger,
    /// A nested section, or a leaf whose shape another pass or its own consumer handles.
    Exempt,
    Unknown,
}

/// Classify a generated field by the type typify derived from its schema type.
fn leaf_kind(ty: &syn::Type, struct_names: &HashSet<String>) -> LeafKind {
    if section_struct_name(ty, struct_names).is_some() {
        return LeafKind::Exempt;
    }
    if is_plain_string(ty) {
        return LeafKind::Text;
    }
    if option_inner(ty).is_some_and(is_plain_string) {
        return LeafKind::OptionalText;
    }
    if is_string_map_string(ty) {
        return LeafKind::StringMap;
    }
    if is_string_map_f64(ty) {
        return LeafKind::NumberMap;
    }
    // A free-form map is a leaf, not a container: it gets the same map-or-JSON-string shape
    // tolerance as the typed maps, so environment-sourced settings decode like YAML-sourced ones.
    if is_json_map(ty) {
        return LeafKind::JsonMap;
    }
    // An optional `integer` leaf uses the same permissive coercion as a plain `i64`, while an
    // absent or null value stays `None`.
    if option_inner(ty)
        .and_then(plain_ident)
        .is_some_and(|ident| ident == "i64")
    {
        return LeafKind::OptionalInteger;
    }
    if is_vec_string(ty)
        || is_string_map_vec_string(ty)
        || is_vec_string_map(ty)
        || is_json_container(ty)
        || is_duration(ty)
    {
        return LeafKind::Exempt;
    }
    match plain_ident(ty) {
        Some(ident) if ident == "bool" => LeafKind::Bool,
        Some(ident) if ident == "i64" => LeafKind::Integer,
        Some(ident) if ident == "f64" => LeafKind::Number,
        _ => LeafKind::Unknown,
    }
}

/// The final path segment of a type carrying no generic arguments (`bool`, `i64`, `String`, ...).
fn plain_ident(ty: &syn::Type) -> Option<&syn::Ident> {
    let syn::Type::Path(tp) = ty else { return None };
    let seg = tp.path.segments.last()?;
    matches!(seg.arguments, syn::PathArguments::None).then_some(&seg.ident)
}

/// If `ty` is `Option<T>`, return `T`.
fn option_inner(ty: &syn::Type) -> Option<&syn::Type> {
    let syn::Type::Path(tp) = ty else { return None };
    let last = tp.path.segments.last()?;
    if last.ident != "Option" {
        return None;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return None;
    };
    match args.args.first()? {
        syn::GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

/// Returns whether `ty` is a raw JSON container, the shape an object-typed or heterogeneous-array
/// leaf keeps so its own consumer can interpret it.
fn is_json_container(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else { return false };
    if tp.path.segments.iter().any(|seg| seg.ident == "serde_json") {
        return true;
    }
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    if last.ident != "Vec" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    matches!(args.args.first(), Some(syn::GenericArgument::Type(inner)) if is_json_container(inner))
}

/// Returns whether `ty` is `Vec<HashMap<String, String>>`, the shape a typed object-array leaf
/// keeps so its own consumer can interpret each item.
fn is_vec_string_map(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else {
        return false;
    };
    let Some(last) = tp.path.segments.last() else {
        return false;
    };
    if last.ident != "Vec" {
        return false;
    }
    let syn::PathArguments::AngleBracketed(args) = &last.arguments else {
        return false;
    };
    match args.args.first() {
        Some(syn::GenericArgument::Type(inner)) => is_string_map_string(inner),
        _ => false,
    }
}

/// Returns whether `ty` is the `std::time::Duration` that `durationize` installs.
fn is_duration(ty: &syn::Type) -> bool {
    plain_ident(ty).is_some_and(|ident| ident == "Duration")
}

/// Resolve a dotted key to the `(owner struct name, leaf field name)` in the generated tree.
///
/// Every non-final segment is a non-optional nested section struct (its type names one of the
/// generated structs); the final segment is the leaf field on the innermost struct.
fn resolve_owner_and_leaf(file: &syn::File, struct_names: &HashSet<String>, dotted: &str) -> (String, String) {
    let segments: Vec<&str> = dotted.split('.').collect();
    let mut current = "DatadogConfiguration".to_string();

    for (i, segment) in segments.iter().enumerate() {
        if i == segments.len() - 1 {
            return (current, (*segment).to_string());
        }
        let field = find_field(file, &current, segment)
            .unwrap_or_else(|| panic!("key `{dotted}`: field `{segment}` not found on struct `{current}`"));
        current = section_struct_name(&field.ty, struct_names)
            .unwrap_or_else(|| panic!("key `{dotted}`: segment `{segment}` is not a nested section"));
    }

    unreachable!("a dotted key always has a final segment");
}

/// Find a named field on the named struct, immutably.
fn find_field<'a>(file: &'a syn::File, struct_name: &str, field_name: &str) -> Option<&'a syn::Field> {
    file.items.iter().find_map(|item| match item {
        Item::Struct(s) if s.ident == struct_name => match &s.fields {
            syn::Fields::Named(named) => named
                .named
                .iter()
                .find(|f| f.ident.as_ref().is_some_and(|id| id == field_name)),
            _ => None,
        },
        _ => None,
    })
}

/// Find a named field on the named struct, mutably.
fn find_field_mut<'a>(file: &'a mut syn::File, struct_name: &str, field_name: &str) -> Option<&'a mut syn::Field> {
    file.items.iter_mut().find_map(|item| match item {
        Item::Struct(s) if s.ident == struct_name => match &mut s.fields {
            syn::Fields::Named(named) => named
                .named
                .iter_mut()
                .find(|f| f.ident.as_ref().is_some_and(|id| id == field_name)),
            _ => None,
        },
        _ => None,
    })
}

/// If `ty` names one of the generated section structs (a bare, non-optional type), return its name.
fn section_struct_name(ty: &syn::Type, struct_names: &HashSet<String>) -> Option<String> {
    let syn::Type::Path(tp) = ty else { return None };
    let ident = tp.path.segments.last()?.ident.to_string();
    struct_names.contains(&ident).then_some(ident)
}

/// Returns whether `ty` is exactly `String`: a final path segment `String` carrying no generic
/// arguments, so `Option<String>` and other wrappers are rejected.
fn is_plain_string(ty: &syn::Type) -> bool {
    let syn::Type::Path(tp) = ty else { return false };
    let Some(seg) = tp.path.segments.last() else {
        return false;
    };
    seg.ident == "String" && matches!(seg.arguments, syn::PathArguments::None)
}

/// Rewrites the fully qualified prelude paths that typify emits to their short, in-scope names.
#[derive(Default)]
struct PathShortener {
    needs_hashmap: bool,
}

impl VisitMut for PathShortener {
    fn visit_path_mut(&mut self, path: &mut syn::Path) {
        // Recurse first so generic arguments (for example `HashMap<String, Vec<String>>`) are
        // shortened before the outer path is collapsed to its final segment.
        visit_mut::visit_path_mut(self, path);

        if path.leading_colon.is_none() {
            return;
        }
        let idents: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let segments: Vec<&str> = idents.iter().map(String::as_str).collect();
        let shorten = match segments.as_slice() {
            ["std", "option", "Option"]
            | ["std", "string", "String"]
            | ["std", "vec", "Vec"]
            | ["std", "boxed", "Box"]
            | ["std", "default", "Default"]
            | ["std", "convert", "TryFrom"]
            | ["std", "convert", "TryInto"] => true,
            ["std", "collections", "HashMap"] => {
                self.needs_hashmap = true;
                true
            }
            _ => false,
        };
        if shorten {
            let last = path.segments.last().cloned().expect("non-empty path");
            path.leading_colon = None;
            path.segments = std::iter::once(last).collect();
        }
    }
}

/// Insert a blank line between top-level items (structs, implementations, modules) for readability.
///
/// Like field spacing, `prettyplease` emits no blank lines between items. Every top-level item ends
/// with a closing brace in the first column, so a blank line is inserted after each `}` that starts
/// at column zero, unless it is the final item.
fn blank_lines_between_items(body: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 64);

    for (i, line) in lines.iter().enumerate() {
        out.push((*line).to_string());

        if *line == "}" {
            if let Some(next) = lines.get(i + 1) {
                if !next.trim().is_empty() {
                    out.push(String::new());
                }
            }
        }
    }

    let mut result = out.join("\n");
    result.push('\n');
    result
}

/// Recursively strip all `#[doc]` attributes from structs, enums, and modules.
fn strip_docs_in_item(item: &mut Item) {
    match item {
        Item::Struct(s) => {
            s.attrs.retain(|a| !is_doc(a));
            for field in &mut s.fields {
                field.attrs.retain(|a| !is_doc(a));
            }
        }
        Item::Enum(e) => {
            e.attrs.retain(|a| !is_doc(a));
            for variant in &mut e.variants {
                variant.attrs.retain(|a| !is_doc(a));
            }
        }
        Item::Mod(m) => {
            if let Some((_, items)) = &mut m.content {
                for inner in items {
                    strip_docs_in_item(inner);
                }
            }
        }
        _ => {}
    }
}

fn is_doc(attr: &Attribute) -> bool {
    matches!(&attr.meta, Meta::NameValue(nv) if nv.path.is_ident("doc"))
}

/// Insert a blank line between struct fields for readability.
///
/// syn/prettyplease do not model blank lines, so this is a text pass over the rendered output. It
/// only acts inside struct field lists: after a field's final line (the one ending in `,`), unless
/// the next line closes the struct.
fn blank_lines_between_fields(body: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_struct = false;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        out.push((*line).to_string());

        if !in_struct {
            if trimmed.starts_with("pub struct ") && trimmed.ends_with('{') {
                in_struct = true;
            }
            continue;
        }

        if trimmed == "}" {
            in_struct = false;
            continue;
        }

        // A line ending in `,` terminates a field (attribute lines end in `]`, the `pub name:`
        // line of a wrapped field ends in `:`). Separate it from the next field.
        if trimmed.ends_with(',') {
            let next = lines.get(i + 1).map(|l| l.trim()).unwrap_or("");
            if next != "}" {
                out.push(String::new());
            }
        }
    }

    let mut result = out.join("\n");
    result.push('\n');
    result
}
