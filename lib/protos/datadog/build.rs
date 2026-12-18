//! Generates the Rust code for the Datadog Agent protobuf definitions.

use std::fs;
use std::path::{Path, PathBuf};

use protobuf::descriptor::field_descriptor_proto::Type;
use protobuf::reflect::FieldDescriptor;
use protobuf::reflect::MessageDescriptor;
use protobuf::reflect::RuntimeFieldType;
use protobuf_codegen::Customize;
use protobuf_codegen::CustomizeCallback;

struct SerdeCapableStructs;

impl CustomizeCallback for SerdeCapableStructs {
    fn message(&self, message: &MessageDescriptor) -> Customize {
        if message.full_name().starts_with("datadog.trace.idx.") {
            return Customize::default();
        }

        println!("Customizing message type '{}'.", message.name());
        Customize::default().before("#[derive(::serde::Serialize, ::serde::Deserialize)]")
    }

    fn field(&self, field: &FieldDescriptor) -> Customize {
        if field.full_name().starts_with("datadog.trace.idx.") {
            return Customize::default();
        }
        if field.full_name() == "datadog.trace.AgentPayload.idxTracerPayloads" {
            // The source field is excluded from the Agent's MessagePack representation with `msg:"-"`. Skipping it
            // here preserves that behavior and avoids requiring Serde implementations for the indexed wire types.
            return Customize::default().before("#[serde(skip)]");
        }

        println!(
            "Customizing field '{}': type={:?} type_name={} label={:?}",
            field.name(),
            field.proto().type_(),
            field.proto().type_name(),
            field.proto().label()
        );

        let before_value = match field.proto().type_() {
            // We apply custom (de)serializers for certain `protobuf`-specific types which don't have their own implementation.
            Type::TYPE_ENUM => get_field_serde_annotation(field, Some("enum")),
            Type::TYPE_BYTES => get_field_serde_annotation(field, Some("bytes")),
            Type::TYPE_MESSAGE => match field.runtime_field_type() {
                RuntimeFieldType::Repeated(_) => get_field_serde_annotation(field, Some("repeated")),
                RuntimeFieldType::Map(_, _) => get_field_serde_annotation(field, Some("map")),
                _ => get_field_serde_annotation(field, Some("message")),
            },
            _ => get_field_serde_annotation(field, None),
        };

        Customize::default().before(before_value.as_str())
    }

    fn special_field(&self, message: &MessageDescriptor, _field: &str) -> Customize {
        if message.full_name().starts_with("datadog.trace.idx.") {
            return Customize::default();
        }

        Customize::default().before("#[serde(skip)]")
    }
}

fn stage_proto(source: impl AsRef<Path>, destination: impl AsRef<Path>, replacements: &[(&str, &str)]) {
    let mut contents = fs::read_to_string(source).expect("failed to read vendored trace proto");
    for (from, to) in replacements {
        contents = contents.replace(from, to);
    }

    let destination = destination.as_ref();
    fs::create_dir_all(destination.parent().expect("staged proto must have a parent directory"))
        .expect("failed to create staged trace proto directory");
    fs::write(destination, contents).expect("failed to write staged trace proto");
}

fn stage_trace_protos() -> PathBuf {
    const VENDORED_TRACE_ROOT: &str = "proto/datadog-agent/datadog/trace";

    let stage_root =
        PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR must be set")).join("trace_proto_staging");
    let staged_trace_root = stage_root.join("datadog/trace");

    stage_proto(
        format!("{VENDORED_TRACE_ROOT}/span.proto"),
        staged_trace_root.join("classic_span.proto"),
        &[],
    );
    stage_proto(
        format!("{VENDORED_TRACE_ROOT}/tracer_payload.proto"),
        staged_trace_root.join("classic_tracer_payload.proto"),
        &[("datadog/trace/span.proto", "datadog/trace/classic_span.proto")],
    );
    stage_proto(
        format!("{VENDORED_TRACE_ROOT}/idx/span.proto"),
        staged_trace_root.join("idx/idx_span.proto"),
        &[],
    );
    stage_proto(
        format!("{VENDORED_TRACE_ROOT}/idx/tracer_payload.proto"),
        staged_trace_root.join("idx/idx_tracer_payload.proto"),
        &[("datadog/trace/idx/span.proto", "datadog/trace/idx/idx_span.proto")],
    );
    stage_proto(
        format!("{VENDORED_TRACE_ROOT}/agent_payload.proto"),
        staged_trace_root.join("agent_payload.proto"),
        &[
            (
                "datadog/trace/tracer_payload.proto",
                "datadog/trace/classic_tracer_payload.proto",
            ),
            (
                "datadog/trace/idx/tracer_payload.proto",
                "datadog/trace/idx/idx_tracer_payload.proto",
            ),
        ],
    );
    stage_proto(
        format!("{VENDORED_TRACE_ROOT}/stats.proto"),
        staged_trace_root.join("stats.proto"),
        &[],
    );

    stage_root
}

fn get_field_serde_annotation(field: &FieldDescriptor, serde_custom_fn_suffix: Option<&str>) -> String {
    // Adjust the case of the field name to match what will be coming from the Go/MessagePack versions of these
    // payloads.
    let field_name = match msgpack_key_override(field) {
        Some(key) => key.to_string(),
        None => field_name_to_go_case(field.name()),
    };

    match serde_custom_fn_suffix {
        Some(suffix) => format!(
            "#[serde(rename = \"{}\", default, serialize_with = \"crate::serde::serialize_proto_{}\", deserialize_with = \"crate::serde::deserialize_proto_{}\")]",
            field_name, suffix, suffix
        ),
        None => format!("#[serde(rename = \"{}\", default)]", field_name),
    }
}

/// Returns the MessagePack key of a field that the stats protocol names differently from its field name.
fn msgpack_key_override(field: &FieldDescriptor) -> Option<&'static str> {
    match field.full_name().as_str() {
        // The stats protocol names this field `srv_src`.
        "datadog.trace.ClientGroupedStats.service_source" => Some("srv_src"),
        _ => None,
    }
}

fn field_name_to_go_case(field_name: &str) -> String {
    // We split the field name on underscores, capitalize each part, and then smoosh it back together without
    // underscores.
    field_name
        .split('_')
        .map(|part| {
            part.chars()
                .enumerate()
                .map(|(i, c)| if i == 0 { c.to_ascii_uppercase() } else { c })
                .collect::<String>()
        })
        .collect::<Vec<String>>()
        .join("")
}

fn protobuf_codegen() -> protobuf_codegen::Codegen {
    let mut codegen = protobuf_codegen::Codegen::new();
    codegen.protoc();

    if let Some(protoc) = std::env::var_os("PROTOC") {
        codegen.protoc_path(Path::new(&protoc));
    }

    codegen
}

fn main() {
    // Always rerun if the build script itself changes.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=proto");
    println!("cargo:rerun-if-env-changed=PROTOC");

    // Handle code generation for pure Protocol Buffers message types.
    let codegen_customize = protobuf_codegen::Customize::default()
        .generate_accessors(true)
        .gen_mod_rs(true)
        .lite_runtime(true);

    // Two separate invocations are required here because the filename of the trace payload is identical,
    // and `protobuf_codegen` ends up trying to generate code to the same output filename, which
    // means that whichever of the two files that gets processed last overwrites the other.
    protobuf_codegen()
        .includes(["proto", "proto/datadog-agent"])
        .inputs([
            "proto/agent-payload/agent_payload.proto",
            "proto/agent-payload/intake_v3.proto",
        ])
        .cargo_out_dir("protos")
        .customize(codegen_customize.clone())
        .run_from_script();

    let staged_trace_root = stage_trace_protos();
    protobuf_codegen()
        .includes([&staged_trace_root])
        .inputs([
            staged_trace_root.join("datadog/trace/stats.proto"),
            staged_trace_root.join("datadog/trace/classic_span.proto"),
            staged_trace_root.join("datadog/trace/classic_tracer_payload.proto"),
            staged_trace_root.join("datadog/trace/idx/idx_span.proto"),
            staged_trace_root.join("datadog/trace/idx/idx_tracer_payload.proto"),
            staged_trace_root.join("datadog/trace/agent_payload.proto"),
        ])
        .cargo_out_dir("trace_protos")
        .customize(codegen_customize.clone())
        .customize_callback(SerdeCapableStructs)
        .run_from_script();

    protobuf_codegen()
        .includes(["proto/sketches-go"])
        .inputs(["proto/sketches-go/ddsketch/pb/ddsketch.proto"])
        .cargo_out_dir("sketch_protos")
        .customize(codegen_customize)
        .run_from_script();

    // Generate piecemeal builder types for incremental trace encoding.
    piecemeal_build::ConfigBuilder::new()
        .input_files(&[
            "proto/datadog-agent/datadog/trace/agent_payload.proto",
            "proto/datadog-agent/datadog/trace/tracer_payload.proto",
            "proto/datadog-agent/datadog/trace/span.proto",
            "proto/datadog-agent/datadog/trace/idx/tracer_payload.proto",
            "proto/datadog-agent/datadog/trace/idx/span.proto",
        ])
        .cargo_output_dir("trace_piecemeal")
        .expect("failed to resolve cargo output directory")
        .include_paths(&["proto/datadog-agent"])
        .compile()
        .expect("piecemeal codegen failed for trace protos");

    // Generate piecemeal builder types for incremental metrics and events encoding.
    piecemeal_build::ConfigBuilder::new()
        .input_files(&["proto/agent-payload/agent_payload.proto"])
        .cargo_output_dir("agent_payload_piecemeal")
        .expect("failed to resolve cargo output directory")
        .include_paths(&["proto"])
        .compile()
        .expect("piecemeal codegen failed for agent payload protos");

    // Handle code generation for gRPC service definitions.
    tonic_prost_build::configure()
        .build_server(true)
        .include_file("api.mod.rs")
        .compile_protos(
            &[
                "proto/datadog-agent/datadog/api/v1/api.proto",
                "proto/datadog-agent/datadog/remoteagent/status.proto",
                "proto/datadog-agent/datadog/remoteagent/telemetry.proto",
                "proto/datadog-agent/datadog/remoteagent/flare.proto",
                "proto/datadog-agent/datadog/remoteagent/command.proto",
            ],
            &["proto", "proto/datadog-agent", "proto/agent-payload"],
        )
        .expect("Failed to build gRPC service definitions for Datadog Agent.");

    tonic_prost_build::configure()
        .build_server(true)
        .include_file("checks.mod.rs")
        .bytes(".datadog.checks.v1.opaque.Opaque.data")
        .compile_protos(
            &[
                "proto/checks/v1/checks.proto",
                "proto/checks/v1/metric.proto",
                "proto/checks/v1/log.proto",
                "proto/checks/v1/service_check.proto",
                "proto/checks/v1/event.proto",
                "proto/checks/v1/opaque.proto",
            ],
            &["proto"],
        )
        .expect("Failed to build gRPC service definitions for Checks IPC.");
}
