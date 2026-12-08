fn main() {
    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_protos(&["proto/datadog/intake/stateful/stateful_transport.proto"], &["proto"])
        .expect("Failed to build the gRPC service definition for the mock intake.");
}
