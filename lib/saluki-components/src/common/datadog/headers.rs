//! Request headers that Datadog clients send with traces.

use http::{HeaderMap, HeaderName};

/// Header that reports that the client already computed APM stats for the traces it sends.
pub(crate) const COMPUTED_STATS_HEADER: HeaderName = HeaderName::from_static("datadog-client-computed-stats");

/// Returns a header's value, if it is valid UTF-8.
///
/// A value with non-ASCII bytes is accepted, which `HeaderValue::to_str` would reject.
pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| simdutf8::basic::from_utf8(value.as_bytes()).ok())
}

/// Returns whether a boolean header value is set and not false.
///
/// The false values are `0`, `f`, `F`, `false`, `FALSE`, and `False`. Any other value, including one that isn't a
/// boolean, is true.
pub(crate) fn is_header_true(value: Option<&str>) -> bool {
    match value {
        None | Some("") => false,
        Some("0" | "f" | "F" | "false" | "FALSE" | "False") => false,
        Some(_) => true,
    }
}
