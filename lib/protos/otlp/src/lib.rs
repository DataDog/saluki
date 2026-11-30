//! OpenTelemetry Protocol Buffers definitions.
#![deny(warnings)]
#![allow(
    clippy::allow_attributes_without_reason,
    reason = "generated protobuf bindings emit bare allow attributes"
)]
#![allow(dead_code, reason = "generated protobuf bindings expose unused items")]
#![allow(clippy::enum_variant_names, reason = "generated from upstream protobuf names")]
#![allow(
    clippy::doc_overindented_list_items,
    reason = "generated from upstream protobuf comments"
)]
#![allow(rustdoc::invalid_html_tags, reason = "generated from upstream protobuf comments")]

mod otlp_include {
    include!(concat!(env!("OUT_DIR"), "/otlp.mod.rs"));
}

pub use otlp_include::*;
