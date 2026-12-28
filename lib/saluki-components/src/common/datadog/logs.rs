//! Metadata of logs payloads.

/// Marks a logs payload that can go to the failover region, in the metadata of the payload.
///
/// Every log of the payload can go there. A logs payload without the mark must not.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MrfLogsPayload;
