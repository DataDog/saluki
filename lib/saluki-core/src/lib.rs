//! Core primitives for building Saluki-based data planes.
#![deny(warnings)]
#![cfg_attr(
    test,
    expect(
        clippy::mutable_key_type,
        reason = "test code uses keys whose interior mutability doesn't change the hash"
    )
)]

#[doc(hidden)]
pub mod reexport {
    pub use pastey::paste;
}

pub mod accounting;
pub mod cache;
pub mod components;
pub mod constants;
pub mod data_model;
pub mod diagnostic;
pub mod health;
pub mod observability;
pub mod pooling;
pub mod runtime;
pub mod support;
pub mod topology;

#[cfg(test)]
pub(crate) mod test_support;
