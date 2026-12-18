//! Generates the typed Datadog Agent configuration code from the schema and overlay.

use std::path::PathBuf;

use datadog_agent_config_overlay_model::{load_composed_schema, schema_gen, Files, SchemaOverlay};

#[path = "build/classifier_gen.rs"]
mod classifier_gen;
#[path = "build/datadog_config_gen.rs"]
mod datadog_config_gen;
#[path = "build/env_reader_gen.rs"]
mod env_reader_gen;
#[path = "build/generated_file.rs"]
mod generated_file;
#[path = "build/witness_gen.rs"]
mod witness_gen;

fn main() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR for build scripts"));
    let files = Files::default();

    let core_schema_dir = files
        .datadog_schema
        .parent()
        .expect("core schema file must have a parent directory");
    println!("cargo:rerun-if-changed={}", core_schema_dir.display());
    println!("cargo:rerun-if-changed={}", files.otel_schema_dir.display());
    println!("cargo:rerun-if-changed={}", files.overlay.display());
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build/classifier_gen.rs");
    println!("cargo:rerun-if-changed=build/datadog_config_gen.rs");
    println!("cargo:rerun-if-changed=build/env_reader_gen.rs");
    println!("cargo:rerun-if-changed=build/witness_gen.rs");
    println!("cargo:rerun-if-changed=build/generated_file.rs");
    // Watch the output as well as the input. Without this, a build against a warm target directory
    // has no reason to re-run codegen, so an edited generated file survives the build and the
    // check-schema-overlay job compares a hand edit against itself.
    println!("cargo:rerun-if-changed=src/generated");

    // Load the composed schema once and pass the in-memory value to every consumer.
    let composed_schema = load_composed_schema(&files.datadog_schema, &files.otel_schema_dir)
        .unwrap_or_else(|e| panic!("failed to load composed schema: {e}"));
    let schema_map = schema_gen::load_schema_from_value(&composed_schema);
    let overlay = SchemaOverlay::load(files).unwrap_or_else(|e| panic!("{e}"));

    classifier_gen::generate(&overlay, &schema_map, &manifest_dir);
    datadog_config_gen::generate(&overlay, &composed_schema, &schema_map, &manifest_dir);
    env_reader_gen::generate(&overlay, &schema_map, &manifest_dir);
    // Must run after datadog_config_gen: it parses the freshly-written datadog_configuration.rs.
    witness_gen::generate(&overlay, &manifest_dir, &out_dir);
}
