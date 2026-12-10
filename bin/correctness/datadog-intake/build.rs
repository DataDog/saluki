//! Generates the Rust types of the protobuf files that the protocols of the mock intake read over gRPC.
//!
//! A protocol is a folder of `src/grpc/`, and a protocol that brings its own `.proto` files keeps them in a `proto/`
//! folder of its own. Rust does not find a `.proto` file by itself: to add a protocol's files, list them in `PROTOS`.
//! The folder that holds them goes in `INCLUDES` once, and the paths in a file's `import` lines start from there.
//!
//! The generated code of a package is in `OUT_DIR`, in a file that has the name of the package, and the protocol includes
//! it in a module of its own.

/// The `.proto` files of the protocols.
const PROTOS: &[&str] = &["src/grpc/stateful_metrics/proto/datadog/stateful/stateful_envelope.proto"];

/// The folders that the paths of the `import` lines of those files start from.
const INCLUDES: &[&str] = &["src/grpc/stateful_metrics/proto"];

fn main() {
    for proto in PROTOS {
        println!("cargo:rerun-if-changed={proto}");
    }
    println!("cargo:rerun-if-changed=build.rs");

    // Only the messages are generated. The intake is a server that is written by hand, because it has to see the calls to
    // methods that no protocol handles, and a protocol's own `.proto` file may not have a service at all. The tests of
    // a protocol call it with a generic client and the generated messages, as a sender does.
    tonic_prost_build::configure()
        .build_server(false)
        .build_client(false)
        .compile_protos(PROTOS, INCLUDES)
        .expect("Failed to build the gRPC types of the protocols of the mock intake.");
}
