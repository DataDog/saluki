//! DogStatsD source.
//!
//! # Design
//!
//! - Datagram sockets (UDP and UDS datagram) share one pool of decoder workers. Decoding on the socket task instead
//!   drops packets during bursts (#2079, #3008).
//! - Each read pins the origin of its sender, from the socket credentials, when the data arrives. The origin isn't
//!   resolved again at decode time, because the PID can belong to a different process by then.
//! - The listener, stream, framing and decoder layers have no generic abstraction in saluki-io. This source is their
//!   only user.
//!
//! # Missing
//!
//! - Create a health handle for each listener.
//! - Handle UDS stream framing without treating EOF the same way as UDP and UDS datagram framing.
//! - Track dispatch failures without depending on whether all events were already iterated.

use crate::common::datadog::dogstatsd::{
    CaptureRecord, DogStatsDCaptureControl, DogStatsDReplayControl, REPLAY_CREDENTIALS_GID,
};

mod forwarder;
use self::forwarder::{forwarder_queue_capacity, PacketForwarder};

mod framer;
use self::framer::{get_framer, DsdFramer, Frame};

mod filters;
pub use self::filters::EnablePayloadsConfiguration;

mod metrics;
use self::metrics::{build_metrics, Metrics};

mod origin;
pub use self::origin::OriginEnrichmentConfiguration;
use self::origin::{origin_from_packet, DogStatsDOriginTagResolver, ProcessOrigin};

mod resolver;
use self::resolver::ContextResolvers;

mod tags;
use self::tags::WellKnownTags;

mod config;
pub use self::config::DogStatsDConfiguration;
use self::config::*;

mod decoder;
use self::decoder::*;

mod listener;
use self::listener::*;

mod listening;
pub use self::listening::DogStatsDListening;

mod packets;
use self::packets::*;

#[cfg(test)]
mod tests;
