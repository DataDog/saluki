//! Checks domain. Carries the checks IPC settings; the checks metrics-encoding settings live in
//! `shared.metrics_encoding`.
// TODO: add the rest of the checks pipeline configuration as the checks pipeline is migrated.

use std::num::NonZeroUsize;

use serde::Serialize;

use crate::defaults::{DEFAULT_CHECKS_IPC_ENDPOINT, DEFAULT_CHECKS_MAX_MESSAGE_SIZE};

// TODO: better name than Domain? Pipeline? Topology? BlueprintConfig?
/// Resolved checks configuration.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Domain {
    /// Address the checks pipeline exposes for IPC with the core Agent.
    ///
    /// This is a Saluki-only field, seeded from the Saluki-only source. It is absent from the
    /// Datadog Agent config schema. Defaults to `tcp://0.0.0.0:5105`.
    pub ipc_endpoint: String,

    /// Maximum size, in bytes, of a gRPC request message on the checks IPC endpoint.
    ///
    /// Defaults to 32 MiB (33,554,432 bytes). The server rejects messages above this limit, and the
    /// configuration rejects `0`. Increase the limit only if checks send larger payloads, which can
    /// increase memory use.
    pub max_message_size: NonZeroUsize,
}

impl Default for Domain {
    fn default() -> Self {
        Self {
            ipc_endpoint: DEFAULT_CHECKS_IPC_ENDPOINT.to_string(),
            max_message_size: DEFAULT_CHECKS_MAX_MESSAGE_SIZE,
        }
    }
}
