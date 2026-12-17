use std::fmt::Write as _;
use std::path::Path;

use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{DescriptorProto, FieldDescriptorProto};

const PROTOS: [&str; 4] = [
    "proto/opentelemetry/proto/collector/metrics/v1/metrics_service.proto",
    "proto/opentelemetry/proto/collector/logs/v1/logs_service.proto",
    "proto/opentelemetry/proto/collector/trace/v1/trace_service.proto",
    "proto/google/rpc/status.proto",
];

/// The derive that gives a message the OTLP JSON encoding.
const SERDE_DERIVE: &str = "#[derive(::serde::Serialize, ::serde::Deserialize)]";

/// The derive of a message with a `oneof`, and of the `oneof`. The build script writes the `Deserialize` of the
/// message.
const SERIALIZE_DERIVE: &str = "#[derive(::serde::Serialize)]";

/// The file in `OUT_DIR` with the `Deserialize` implementations of the messages with a `oneof`.
const ONEOF_MESSAGES: &str = "otlp_oneof_messages.rs";

/// The fields that hold a trace or span identifier, with its length in bytes.
///
/// OTLP JSON writes an identifier as hex, and not as base64 like other `bytes` fields. The Collector selects them by
/// name, so this does too.
const IDS: [(&str, usize); 3] = [("trace_id", 16), ("span_id", 8), ("parent_span_id", 8)];

fn main() {
    // Always rerun if the build script itself changes.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=proto");

    // The comments of `google.rpc.Status` link to `google.rpc.Code`, which isn't generated, so rustdoc can't resolve
    // them. The builder's own `disable_comments` only drops service comments, so this goes through the prost config.
    let mut config = tonic_prost_build::Config::new();
    config.disable_comments([".google.rpc"]);
    let fds = config
        .load_fds(&PROTOS, &["proto"])
        .expect("failed to load the OTLP proto descriptors");

    // Handle code generation for gRPC service definitions.
    let mut builder = tonic_prost_build::configure()
        .type_attribute(".", "#[allow(clippy::all)]")
        .field_attribute(".", "#[allow(clippy::all)]") // Clippy doesn't like the double spaces in the OTLP proto
        .build_server(true)
        .build_client(true)
        // The local codec lets a message type choose how it decodes.
        .codec_path("crate::codec::OtlpCodec")
        .include_file("otlp.mod.rs");

    let packages: Vec<&str> = fds.file.iter().map(|file| file.package()).collect();
    let mut oneof_messages = String::new();
    for file in &fds.file {
        for message in &file.message_type {
            builder = add_serde(
                builder,
                &mut oneof_messages,
                &packages,
                &format!(".{}", file.package()),
                message,
            );
        }
    }
    let out_dir = std::env::var("OUT_DIR").expect("cargo should set OUT_DIR");
    std::fs::write(Path::new(&out_dir).join(ONEOF_MESSAGES), oneof_messages)
        .expect("failed to write the Deserialize implementations of the messages with a oneof");

    builder
        .compile_fds_with_config(fds, config)
        .expect("failed to build gRPC service definitions for OTLP");
}

/// Adds the serde attributes of `message`, whose parent has the fully qualified name `parent`, and of its nested
/// messages. If the message has a `oneof`, this appends its `Deserialize` to `oneof_messages`.
///
/// The attribute paths have no leading dot, so they match only the path itself. A path with a leading dot also matches
/// every path under it: the attributes of a `oneof` field would land on its variants too.
fn add_serde(
    mut builder: tonic_prost_build::Builder, oneof_messages: &mut String, packages: &[&str], parent: &str,
    message: &DescriptorProto,
) -> tonic_prost_build::Builder {
    let path = format!("{}.{}", parent, message.name());
    assert!(
        !message.options.as_ref().is_some_and(|options| options.map_entry()),
        "{path}: map fields have no OTLP JSON encoding here"
    );

    // serde derive decodes a `oneof` only through `flatten`, which buffers the variants. So a message with a `oneof`
    // derives only `Serialize`, and this writes its `Deserialize`.
    let has_oneof = message.field.iter().any(|field| real_oneof(field).is_some());
    builder = builder.message_attribute(&path[1..], if has_oneof { SERIALIZE_DERIVE } else { SERDE_DERIVE });
    for (index, oneof) in message.oneof_decl.iter().enumerate() {
        if message.field.iter().any(|field| real_oneof(field) == Some(index)) {
            let oneof_path = format!("{}.{}", &path[1..], oneof.name());
            builder = builder
                .enum_attribute(&oneof_path, SERIALIZE_DERIVE)
                .field_attribute(&oneof_path, "#[serde(flatten)]");
        }
    }

    for field in &message.field {
        let oneof = real_oneof(field);
        let field_path = match oneof {
            Some(index) => format!("{}.{}.{}", &path[1..], message.oneof_decl[index].name(), field.name()),
            None => format!("{}.{}", &path[1..], field.name()),
        };
        builder = builder.field_attribute(
            &field_path,
            field_serde_attribute(packages, field, oneof.is_some(), !has_oneof),
        );
    }
    if has_oneof {
        oneof_messages.push_str(&oneof_message_impl(packages, &path, message));
    }

    for nested in &message.nested_type {
        builder = add_serde(builder, oneof_messages, packages, &path, nested);
    }
    builder
}

/// Returns the index of the `oneof` of `field`, if the field is in one.
///
/// A proto3 `optional` field has a synthetic `oneof`, which `prost` generates as an `Option` field and not as a
/// `oneof`.
fn real_oneof(field: &FieldDescriptorProto) -> Option<usize> {
    field
        .oneof_index
        .filter(|_| !field.proto3_optional())
        .map(|index| index as usize)
}

/// Returns the JSON name of `field`.
fn json_name(field: &FieldDescriptorProto) -> &str {
    field
        .json_name
        .as_deref()
        .unwrap_or_else(|| panic!("protoc should set the JSON name of '{}'", field.name()))
}

/// Returns the serde attribute of `field`, which is a `oneof` variant if `variant` is `true`. The attribute has the
/// arguments of `Deserialize` only if `deserialize` is `true`.
fn field_serde_attribute(packages: &[&str], field: &FieldDescriptorProto, variant: bool, deserialize: bool) -> String {
    // prost maps the well-known types to `prost_types`, which has no serde implementations. The only such field is
    // `google.rpc.Status.details`, which ADP never fills.
    if field.type_name().starts_with(".google.protobuf.") {
        return "#[serde(skip)]".to_string();
    }

    let name = field.name();
    let json_name = json_name(field);
    let mut args = vec![format!("rename = \"{json_name}\"")];
    if deserialize && json_name != name {
        args.push(format!("alias = \"{name}\""));
    }
    if deserialize && !variant {
        args.push("default".to_string());
    }

    let (serialize_helper, deserialize_helper) = field_helpers(packages, field, variant);
    if let Some(helper) = serialize_helper {
        args.push(format!("serialize_with = \"crate::serde::serialize_proto_{helper}\""));
    }
    if let Some(helper) = deserialize_helper.filter(|_| deserialize) {
        args.push(format!(
            "deserialize_with = \"crate::serde::deserialize_proto_{helper}\""
        ));
    }
    if !variant {
        args.push("skip_serializing_if = \"crate::serde::is_default\"".to_string());
    }
    format!("#[serde({})]", args.join(", "))
}

/// Returns the `OneofMessage` and `Deserialize` implementations of `message`, which has the fully qualified name `path`
/// and holds a `oneof`. They are included in the `crate::serde` module.
fn oneof_message_impl(packages: &[&str], path: &str, message: &DescriptorProto) -> String {
    let rust_type = rust_type_path(packages, path);
    let mut fields = Vec::new();
    let mut variants = 0;
    let mut keys = String::new();
    let mut values = String::new();
    for field in &message.field {
        // `field_serde_attribute` skips the well-known types, so decoding leaves them at their default.
        if field.type_name().starts_with(".google.protobuf.") {
            continue;
        }

        let oneof = real_oneof(field);
        let key = match oneof {
            Some(_) => {
                variants += 1;
                format!("OneofKey::Variant({})", variants - 1)
            }
            None => {
                fields.push(format!("{:?}", json_name(field)));
                format!("OneofKey::Field({})", fields.len() - 1)
            }
        };
        let names = match json_name(field) == field.name() {
            true => format!("{:?}", field.name()),
            false => format!("{:?} | {:?}", json_name(field), field.name()),
        };
        writeln!(keys, "            {names} => Some({key}),").unwrap();

        let rust_type = rust_field_type(packages, field, oneof.is_some());
        let value = match field_helpers(packages, field, oneof.is_some()).1 {
            Some(helper) => format!("next_value_with!(map, {rust_type}, deserialize_proto_{helper})?"),
            None => format!("map.next_value::<{rust_type}>()?"),
        };
        let value = match oneof {
            Some(index) => {
                let oneof = message.oneof_decl[index].name();
                let oneof_type = rust_type_path(packages, &format!("{path}.{}", to_upper_camel(oneof)));
                format!(
                    "self.{oneof} = Some({oneof_type}::{}({value}))",
                    to_upper_camel(field.name())
                )
            }
            None => format!("self.{} = {value}", field.name()),
        };
        writeln!(values, "            {key} => {value},").unwrap();
    }
    assert!(
        fields.len() <= 64,
        "{path}: a message with a oneof has at most 64 fields here"
    );

    let name = message.name();
    let fields = fields.join(", ");
    format!(
        r#"
impl OneofMessage for {rust_type} {{
    const NAME: &'static str = "{name}";
    const FIELDS: &'static [&'static str] = &[{fields}];

    fn key(name: &str) -> Option<OneofKey> {{
        match name {{
{keys}            _ => None,
        }}
    }}

    fn decode_value<'de, A: MapAccess<'de>>(&mut self, key: OneofKey, map: &mut A) -> Result<(), A::Error> {{
        match key {{
{values}            key => unreachable!("{name} has no key {{key:?}}"),
        }}
        Ok(())
    }}
}}

impl<'de> Deserialize<'de> for {rust_type} {{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {{
        deserialize_oneof_message(deserializer)
    }}
}}
"#
    )
}

/// Returns the suffixes of the serialize and deserialize helpers of `field`, if the field needs them. The field is a
/// `oneof` variant if `variant` is `true`.
fn field_helpers(
    packages: &[&str], field: &FieldDescriptorProto, variant: bool,
) -> (Option<&'static str>, Option<String>) {
    let name = field.name();
    let repeated = field.label() == Label::Repeated;
    let single = |kind: &str| {
        assert!(
            !repeated,
            "'{name}': repeated {kind} fields have no OTLP JSON encoding here"
        );
    };

    if let Some((_, length)) = IDS.iter().find(|(id, _)| *id == name) {
        assert_eq!(field.r#type(), Type::Bytes, "the identifier '{name}' should be bytes");
        single("identifier");
        return (Some("id"), Some(format!("id::<{length}, _>")));
    }

    match field.r#type() {
        Type::Int32
        | Type::Int64
        | Type::Uint32
        | Type::Uint64
        | Type::Sint32
        | Type::Sint64
        | Type::Fixed32
        | Type::Fixed64
        | Type::Sfixed32
        | Type::Sfixed64 => match repeated {
            true => (Some("repeated_int"), Some("repeated_int".to_string())),
            false => (Some("int"), Some("int".to_string())),
        },
        Type::Double if repeated => (Some("repeated_float"), Some("repeated_float".to_string())),
        Type::Double if field.proto3_optional() => (Some("optional_float"), Some("optional_float".to_string())),
        Type::Double => (Some("float"), Some("float".to_string())),
        Type::Enum => {
            single("enum");
            let rust_type = rust_type_path(packages, field.type_name());
            (None, Some(format!("enum::<{rust_type}, _>")))
        }
        Type::Bytes => {
            single("bytes");
            (Some("bytes"), Some("bytes".to_string()))
        }
        Type::String | Type::Message if repeated => (None, Some("repeated".to_string())),
        Type::String => (None, Some("string".to_string())),
        // A message field is an `Option`, where `null` gives `None`. A message variant is not.
        Type::Message if variant => (None, Some("message".to_string())),
        Type::Message | Type::Bool => (None, None),
        other => panic!("'{name}': {other:?} fields have no OTLP JSON encoding here"),
    }
}

/// Returns the Rust type that `prost` generates for `field`, which is a `oneof` variant if `variant` is `true`.
fn rust_field_type(packages: &[&str], field: &FieldDescriptorProto, variant: bool) -> String {
    let rust_type = match field.r#type() {
        Type::Int32 | Type::Sint32 | Type::Sfixed32 | Type::Enum => "i32".to_string(),
        Type::Int64 | Type::Sint64 | Type::Sfixed64 => "i64".to_string(),
        Type::Uint32 | Type::Fixed32 => "u32".to_string(),
        Type::Uint64 | Type::Fixed64 => "u64".to_string(),
        Type::Double => "f64".to_string(),
        Type::Bool => "bool".to_string(),
        Type::String => "String".to_string(),
        Type::Bytes => "Vec<u8>".to_string(),
        Type::Message => rust_type_path(packages, field.type_name()),
        other => panic!("'{}': {other:?} fields have no OTLP JSON encoding here", field.name()),
    };
    if field.label() == Label::Repeated {
        format!("Vec<{rust_type}>")
    } else if !variant && (field.r#type() == Type::Message || field.proto3_optional()) {
        format!("Option<{rust_type}>")
    } else {
        rust_type
    }
}

/// Returns the Rust path of the type that `prost` generates for the fully qualified proto type `type_name`.
fn rust_type_path(packages: &[&str], type_name: &str) -> String {
    let package = packages
        .iter()
        .filter(|package| type_name.starts_with(&format!(".{package}.")))
        .max_by_key(|package| package.len())
        .unwrap_or_else(|| panic!("the type '{type_name}' should be in a package"));
    let mut names: Vec<&str> = type_name[package.len() + 2..].split('.').collect();
    let type_ident = names.pop().expect("a type name should not be empty");

    let mut path = vec!["crate".to_string()];
    path.extend(package.split('.').map(str::to_string));
    path.extend(names.into_iter().map(to_snake));
    path.push(type_ident.to_string());
    path.join("::")
}

/// Returns the module name that `prost` gives to the nested types of a message.
fn to_snake(message: &str) -> String {
    let mut snake = String::new();
    for (index, c) in message.chars().enumerate() {
        if c.is_ascii_uppercase() && index > 0 {
            snake.push('_');
        }
        snake.push(c.to_ascii_lowercase());
    }
    snake
}

/// Returns the name that `prost` gives to the type of a `oneof`, or to a variant.
fn to_upper_camel(name: &str) -> String {
    name.split('_')
        .flat_map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|first| first.to_ascii_uppercase())
                .into_iter()
                .chain(chars)
        })
        .collect()
}
