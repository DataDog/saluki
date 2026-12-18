//! I/O primitives for Saluki: buffers, compression, decoding, and networking.

#![deny(warnings)]

/// I/O buffer types and traits.
pub mod buf;
/// Compression schemes and compressing writers.
pub mod compression;
/// Framing and decoding of incoming data.
pub mod deser;
/// Networking: addresses, listeners, clients, servers, and utilities.
pub mod net;
