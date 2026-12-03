use std::{collections::BTreeMap, fmt};

use bytes::Bytes;
use prost::Message;
use saluki_common::opaque::OpaqueType;
use saluki_error::GenericError;

/// Carries one check payload for the Datadog event platform intake.
///
/// A check producer can send this event to Agent Data Plane over the checks IPC as an
/// [`Opaque`](saluki_common::opaque::Opaque) value. The event gives a forwarder the routing information and HTTP
/// headers it needs to send the payload without parsing it.
#[derive(Clone, PartialEq, Message)]
#[prost(skip_debug)]
pub struct EventPlatformEvent {
    /// The producer's event type, such as `dbm-samples` for Database Monitoring query samples.
    ///
    /// This identifies the track, which defines the intake endpoint and how the sender groups events into requests.
    #[prost(string, tag = "1")]
    track: String,

    /// The HTTP headers that the producer supplies for the intake request, such as `Content-Type`.
    ///
    /// The sender copies these headers to the request and adds headers such as `DD-API-KEY`.
    #[prost(btree_map = "string, string", tag = "2")]
    headers: BTreeMap<String, String>,

    /// The raw payload bytes in the track's format, such as JSON or protobuf.
    #[prost(bytes = "bytes", tag = "3")]
    body: Bytes,
}

impl EventPlatformEvent {
    /// Creates a new `EventPlatformEvent` for the given track, with the given headers and body.
    pub fn new(track: impl Into<String>, headers: BTreeMap<String, String>, body: Bytes) -> Self {
        Self {
            track: track.into(),
            headers,
            body,
        }
    }

    /// Returns the event type that identifies the intake track, such as `dbm-samples`.
    ///
    /// Use [`Track::by_event_type`](crate::Track::by_event_type) to look up the track's endpoint and batching settings.
    pub fn track(&self) -> &str {
        &self.track
    }

    /// Returns the producer's HTTP headers for the intake request.
    ///
    /// Use [`Track::headers`](crate::Track::headers) to build these headers.
    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    /// Returns the raw payload bytes.
    pub fn body(&self) -> &Bytes {
        &self.body
    }
}

impl fmt::Debug for EventPlatformEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The body can be large, so we show only its length.
        f.debug_struct("EventPlatformEvent")
            .field("track", &self.track)
            .field("headers", &self.headers)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl OpaqueType for EventPlatformEvent {
    const TYPE_NAME: &'static str = "datadog.agent.event_platform.v1.EventPlatformEvent";

    fn encode(&self) -> Bytes {
        Bytes::from(self.encode_to_vec())
    }

    fn try_decode(data: Bytes) -> Result<Self, GenericError> {
        Ok(<Self as Message>::decode(data)?)
    }
}

#[cfg(test)]
mod tests {
    use saluki_common::opaque::Opaque;

    use super::*;

    #[test]
    fn an_event_round_trips_through_an_opaque_value() {
        // A protobuf body can hold NUL bytes, and bytes that aren't UTF-8.
        let headers = BTreeMap::from([("Content-Type".to_string(), "application/x-protobuf".to_string())]);
        let event = EventPlatformEvent::new("genresources", headers, Bytes::from_static(b"\x0a\x00\xff\xfe"));

        let opaque = Opaque::encode(&event);

        assert_eq!(opaque.type_name(), EventPlatformEvent::TYPE_NAME);
        assert_eq!(
            opaque.try_decode::<EventPlatformEvent>().expect("should decode"),
            Some(event)
        );
    }

    #[test]
    fn invalid_data_fails_to_decode() {
        // A varint that never ends.
        let opaque = Opaque::new(EventPlatformEvent::TYPE_NAME, Bytes::from_static(&[0xff, 0xff, 0xff]));

        assert!(opaque.try_decode::<EventPlatformEvent>().is_err());
    }
}
