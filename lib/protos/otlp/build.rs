use prost_types::field_descriptor_proto::{Label, Type};
use prost_types::{DescriptorProto, FieldDescriptorProto};

const PROTOS: [&str; 4] = [
    "proto/opentelemetry/proto/collector/metrics/v1/metrics_service.proto",
    "proto/opentelemetry/proto/collector/logs/v1/logs_service.proto",
    "proto/opentelemetry/proto/collector/trace/v1/trace_service.proto",
    "proto/google/rpc/status.proto",
];

/// The derive that gives a message or a `oneof` the OTLP JSON encoding.
const SERDE_DERIVE: &str = "#[derive(::serde::Serialize, ::serde::Deserialize)]";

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
        .message_attribute(".", SERDE_DERIVE)
        .build_server(true)
        .build_client(true)
        // The local codec lets a message type choose how it decodes.
        .codec_path("crate::codec::OtlpCodec")
        .include_file("otlp.mod.rs");

    let packages: Vec<&str> = fds.file.iter().map(|file| file.package()).collect();
    for file in &fds.file {
        for message in &file.message_type {
            builder = add_serde_attributes(builder, &packages, &format!(".{}", file.package()), message);
        }
    }

    builder
        .compile_fds_with_config(fds, config)
        .expect("failed to build gRPC service definitions for OTLP");
}

/// Adds the serde attributes of `message`, whose parent has the fully qualified name `parent`, and of its nested
/// messages.
///
/// The attribute paths have no leading dot, so they match only the path itself. A path with a leading dot also matches
/// every path under it: the attributes of a `oneof` field would land on its variants too.
fn add_serde_attributes(
    mut builder: tonic_prost_build::Builder, packages: &[&str], parent: &str, message: &DescriptorProto,
) -> tonic_prost_build::Builder {
    let path = format!("{}.{}", parent, message.name());
    assert!(
        !message.options.as_ref().is_some_and(|options| options.map_entry()),
        "{path}: map fields have no OTLP JSON encoding here"
    );

    // A proto3 `optional` field has a synthetic oneof, which prost generates as an `Option` field and not as a oneof.
    let is_real_oneof = |index: i32| {
        message
            .field
            .iter()
            .any(|field| field.oneof_index == Some(index) && !field.proto3_optional())
    };
    for (index, oneof) in message.oneof_decl.iter().enumerate() {
        if !is_real_oneof(index as i32) {
            continue;
        }
        let oneof_path = format!("{}.{}", &path[1..], oneof.name());
        builder = builder.enum_attribute(&oneof_path, SERDE_DERIVE).field_attribute(
            &oneof_path,
            "#[serde(flatten, deserialize_with = \"crate::serde::deserialize_proto_oneof\")]",
        );
    }

    for field in &message.field {
        let oneof = field
            .oneof_index
            .filter(|index| !field.proto3_optional() && is_real_oneof(*index));
        let field_path = match oneof {
            Some(index) => format!(
                "{}.{}.{}",
                &path[1..],
                message.oneof_decl[index as usize].name(),
                field.name()
            ),
            None => format!("{}.{}", &path[1..], field.name()),
        };
        builder = builder.field_attribute(&field_path, field_serde_attribute(packages, field, oneof.is_some()));
    }

    for nested in &message.nested_type {
        builder = add_serde_attributes(builder, packages, &path, nested);
    }
    builder
}

/// Returns the serde attribute of `field`, which is a `oneof` variant if `variant` is `true`.
fn field_serde_attribute(packages: &[&str], field: &FieldDescriptorProto, variant: bool) -> String {
    // prost maps the well-known types to `prost_types`, which has no serde implementations. The only such field is
    // `google.rpc.Status.details`, which ADP never fills.
    if field.type_name().starts_with(".google.protobuf.") {
        return "#[serde(skip)]".to_string();
    }

    let name = field.name();
    let json_name = field
        .json_name
        .as_deref()
        .unwrap_or_else(|| panic!("protoc should set the JSON name of '{name}'"));
    let mut args = vec![format!("rename = \"{json_name}\"")];
    if json_name != name {
        args.push(format!("alias = \"{name}\""));
    }
    if !variant {
        args.push("default".to_string());
    }

    let (serialize, deserialize) = field_helpers(packages, field, variant);
    if let Some(serialize) = serialize {
        args.push(format!(
            "serialize_with = \"crate::serde::serialize_proto_{serialize}\""
        ));
    }
    if let Some(deserialize) = deserialize {
        args.push(format!(
            "deserialize_with = \"crate::serde::deserialize_proto_{deserialize}\""
        ));
    }
    if !variant {
        args.push("skip_serializing_if = \"crate::serde::is_default\"".to_string());
    }
    format!("#[serde({})]", args.join(", "))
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
