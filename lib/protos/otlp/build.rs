//! Generates the Rust code for the OpenTelemetry protobuf definitions.

fn main() {
    // Always rerun if the build script itself changes.
    println!("cargo:rerun-if-changed=build.rs");

    // The comments of `google.rpc.Status` link to `google.rpc.Code`, which isn't generated, so rustdoc can't resolve
    // them. The builder's own `disable_comments` only drops service comments, so this goes through the prost config.
    let mut config = tonic_prost_build::Config::new();
    config.disable_comments([".google.rpc"]);

    // Handle code generation for gRPC service definitions.
    tonic_prost_build::configure()
        .field_attribute(".", "#[allow(clippy::all)]") // Clippy doesn't like the double spaces in the OTLP proto
        .build_server(true)
        .build_client(true)
        // The local codec lets a message type choose how it decodes.
        .codec_path("crate::codec::OtlpCodec")
        .include_file("otlp.mod.rs")
        .compile_with_config(
            config,
            &[
                "proto/opentelemetry/proto/collector/metrics/v1/metrics_service.proto",
                "proto/opentelemetry/proto/collector/logs/v1/logs_service.proto",
                "proto/opentelemetry/proto/collector/trace/v1/trace_service.proto",
                "proto/google/rpc/status.proto",
            ],
            &["proto"],
        )
        .expect("failed to build gRPC service definitions for OTLP");
}
