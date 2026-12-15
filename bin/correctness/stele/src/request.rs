use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// A single intake request, as captured by the fake intake.
///
/// The request carries the items that the intake decoded from its payload. The item type depends on the signal.
///
/// The intake numbers each request that it stores and notes when it stored it. See [`IntakeRequest::seq`] and
/// [`IntakeRequest::received_at`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IntakeRequest<T> {
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    received_at: Option<String>,
    path: String,
    headers: BTreeMap<String, String>,
    items: T,
}

impl<T> IntakeRequest<T> {
    /// Creates a new `IntakeRequest`.
    ///
    /// Header names are lowercased. When a header appears more than once, its values are joined with `, `.
    ///
    /// The request has no sequence number and no arrival time. Use [`IntakeRequest::with_arrival`] to set them.
    pub fn new<'a, I>(path: impl Into<String>, headers: I, items: T) -> Self
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut header_map = BTreeMap::<String, String>::new();
        for (name, value) in headers {
            header_map
                .entry(name.to_ascii_lowercase())
                .and_modify(|existing| {
                    existing.push_str(", ");
                    existing.push_str(value);
                })
                .or_insert_with(|| value.to_string());
        }

        Self {
            seq: 0,
            received_at: None,
            path: path.into(),
            headers: header_map,
            items,
        }
    }

    /// Sets the sequence number and the arrival time of the request.
    ///
    /// `received_at` is the intake's clock when it stored the request, in RFC 3339 UTC with milliseconds.
    pub fn with_arrival(mut self, seq: u64, received_at: impl Into<String>) -> Self {
        self.seq = seq;
        self.received_at = Some(received_at.into());
        self
    }

    /// Returns the sequence number that the intake gave the request, or 0 if the request did not come from an intake.
    ///
    /// The intake counts from 1, with one counter for all of its routes. Numbers never repeat and never go back, but
    /// the numbers on one route have gaps.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Returns the time at which the intake stored the request, if the request came from an intake.
    ///
    /// The format is RFC 3339 in UTC, with milliseconds. It is for people who read a dump. Use [`IntakeRequest::seq`]
    /// to order requests.
    pub fn received_at(&self) -> Option<&str> {
        self.received_at.as_deref()
    }

    /// Returns the request path.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns the request headers, keyed by lowercased name.
    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.headers
    }

    /// Returns the value of the given header, matched case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    /// Returns the items carried by the request.
    pub fn items(&self) -> &T {
        &self.items
    }
}

#[cfg(test)]
mod tests {
    use super::IntakeRequest;

    #[test]
    fn headers_are_lowercased_and_repeated_values_joined() {
        let request = IntakeRequest::new(
            "/api/v2/series",
            [("User-Agent", "agent/1.0"), ("X-Tag", "a"), ("x-tag", "b")],
            Vec::<u32>::new(),
        );

        assert_eq!(request.path(), "/api/v2/series");
        assert_eq!(request.header("USER-AGENT"), Some("agent/1.0"));
        assert_eq!(request.header("x-tag"), Some("a, b"));
        assert_eq!(request.header("missing"), None);
        assert_eq!(request.headers().len(), 2);
    }

    #[test]
    fn arrival_defaults_to_unset_and_round_trips_through_json() {
        let request = IntakeRequest::new("/api/v2/series", [], vec![1u32]);
        assert_eq!(request.seq(), 0);
        assert_eq!(request.received_at(), None);

        let request = request.with_arrival(977, "2026-12-10T10:00:31.204Z");
        assert_eq!(request.seq(), 977);
        assert_eq!(request.received_at(), Some("2026-12-10T10:00:31.204Z"));

        let decoded: IntakeRequest<Vec<u32>> = serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    fn a_record_without_arrival_fields_decodes() {
        let record = r#"{"path":"/api/v2/series","headers":{},"items":[1]}"#;
        let request: IntakeRequest<Vec<u32>> = serde_json::from_str(record).unwrap();

        assert_eq!(request.seq(), 0);
        assert_eq!(request.received_at(), None);
    }
}
