//! containerd Protocol Buffers definitions.
#![deny(warnings)]
#![allow(
    rustdoc::invalid_html_tags,
    reason = "the protobuf comments hold text that looks like HTML tags"
)]

#[allow(
    dead_code,
    missing_docs,
    clippy::allow_attributes_without_reason,
    clippy::missing_errors_doc,
    clippy::too_long_first_doc_paragraph,
    reason = "prost and tonic generate this code"
)]
mod containerd_include {
    include!(concat!(env!("OUT_DIR"), "/containerd.mod.rs"));
}

pub use containerd_include::containerd::*;
