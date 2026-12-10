//! Generates the Rust types of the `.proto` files that the protocols of the mock intake read over gRPC.
//!
//! Rust does not find a `.proto` file by itself: list a protocol's files in `PROTOS`. The folders that the paths of
//! `import` lines start from go in `INCLUDES`. The generated code of a package is in `OUT_DIR`.

/// The `.proto` files of the protocols.
const PROTOS: &[&str] = &["src/grpc/stateful_metrics/proto/datadog/stateful/stateful_envelope.proto"];

/// The folders that the paths of the `import` lines of those files start from.
const INCLUDES: &[&str] = &["src/grpc/stateful_metrics/proto"];

fn main() {
    for proto in PROTOS {
        println!("cargo:rerun-if-changed={proto}");
    }
    println!("cargo:rerun-if-changed=build.rs");

    // Only the messages: the server is written by hand, because it has to see calls to methods that no protocol handles.
    tonic_prost_build::configure()
        .build_server(false)
        .build_client(false)
        .compile_protos(PROTOS, INCLUDES)
        .expect("Failed to build the gRPC types of the protocols of the mock intake.");
}
