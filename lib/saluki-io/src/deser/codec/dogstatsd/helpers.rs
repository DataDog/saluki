use nom::{
    bytes::complete::tag,
    character::complete::u64 as parse_u64,
    combinator::{all_consuming, rest},
    error::{Error, ErrorKind},
    sequence::preceded,
    IResult, Parser,
};
use saluki_core::data_model::{origin::OriginTagCardinality, tags::RawTags};

use super::{DogStatsDCodecConfiguration, NomParserError};

/// Parses one or more bytes matching `pred` and returns them as a string.
///
/// # Safety
///
/// It is the callers responsibility to ensure that the predicate being used enforces the allowance of _only_ ASCII
/// characters.
macro_rules! unsafe_ascii_while1 {
    ($input:expr, $pred:expr, $message:literal) => {
        ::nom::Parser::parse(
            &mut ::nom::combinator::map(::nom::bytes::complete::take_while1($pred), |b: &[u8]| {
                saluki_antithesis::always!(b.is_ascii(), $message);
                // SAFETY: `pred` only accepts ASCII bytes, which are valid UTF-8.
                unsafe { std::str::from_utf8_unchecked(b) }
            }),
            $input,
        )
    };
}

/// DogStatsD message type.
#[derive(Eq, PartialEq)]
pub enum MessageType {
    /// A metric sample.
    MetricSample,
    /// An event.
    Event,
    /// A service check.
    ServiceCheck,
}

pub const EVENT_PREFIX: &[u8] = b"_e{";
pub const SERVICE_CHECK_PREFIX: &[u8] = b"_sc|";

pub const TIMESTAMP_PREFIX: &[u8] = b"d:";
pub const HOSTNAME_PREFIX: &[u8] = b"h:";
pub const AGGREGATION_KEY_PREFIX: &[u8] = b"k:";
pub const PRIORITY_PREFIX: &[u8] = b"p:";
pub const SOURCE_TYPE_PREFIX: &[u8] = b"s:";
pub const ALERT_TYPE_PREFIX: &[u8] = b"t:";
pub const TAGS_PREFIX: &[u8] = b"#";
pub const SERVICE_CHECK_MESSAGE_PREFIX: &[u8] = b"m:";
pub const LOCAL_DATA_PREFIX: &[u8] = b"c:";
pub const EXTERNAL_DATA_PREFIX: &[u8] = b"e:";
pub const CARDINALITY_PREFIX: &[u8] = b"card:";

/// Parses the given raw payload and returns the DogStatsD message type.
///
/// If the payload isn't an event or service check, it's assumed to be a metric.
#[inline]
pub fn parse_message_type(data: &[u8]) -> MessageType {
    if data.starts_with(EVENT_PREFIX) {
        return MessageType::Event;
    } else if data.starts_with(SERVICE_CHECK_PREFIX) {
        return MessageType::ServiceCheck;
    }
    MessageType::MetricSample
}

/// Splits the input buffer at the given delimiter.
///
/// If the delimiter isn't found, or the input buffer is empty, `None` is returned. Otherwise, the buffer is
/// split into two parts at the delimiter, and the delimiter is _not_ included.
#[inline]
pub fn split_at_delimiter(input: &[u8], delimiter: u8) -> Option<(&[u8], &[u8])> {
    match memchr::memchr(delimiter, input) {
        Some(index) => Some((&input[0..index], &input[index + 1..input.len()])),
        None => {
            if input.is_empty() {
                None
            } else {
                Some((input, &[]))
            }
        }
    }
}

/// Parses an entire field as `prefix` followed by a value matching `parser`.
#[inline]
pub fn field<'a, P>(chunk: &'a [u8], prefix: &'static [u8], parser: P) -> Result<P::Output, NomParserError<'a>>
where
    P: Parser<&'a [u8], Error = Error<&'a [u8]>>,
{
    all_consuming(preceded(tag(prefix), parser))
        .parse(chunk)
        .map(|(_, value)| value)
}

/// Client-provided origin fields of a packet.
///
/// See the [DogStatsD datagram format][datagram] reference for the protocol versions that introduced each field.
///
/// [datagram]: https://docs.datadoghq.com/extend/dogstatsd/datagram_shell/?tab=metrics
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ClientOrigin<'a> {
    /// Local Data, carried in the `c:` field (protocol v1.2, extended in v1.4).
    ///
    /// Identifies the workload that emitted the packet. Carries a container ID (`ci-<id>`) or, when unavailable, a
    /// cgroup node inode (`in-<inode>`).
    pub local_data: Option<&'a str>,

    /// External Data, carried in the `e:` field (protocol v1.5).
    ///
    /// Used to convey a richer blob of workload identity data resolved by the receiver.
    pub external_data: Option<&'a str>,

    /// Cardinality hint for origin tag enrichment, carried in the `card:` field (protocol v1.6).
    ///
    /// Specifies which origin tags the receiver should attach to the packet.
    pub cardinality: Option<OriginTagCardinality>,
}

/// Maps the input slice as a UTF-8 string.
///
/// # Errors
///
/// If the input slice isn't valid UTF-8, an error is returned.
#[inline]
pub fn utf8(input: &[u8]) -> IResult<&[u8], &str> {
    match simdutf8::basic::from_utf8(input) {
        Ok(s) => Ok((&[], s)),
        Err(_) => Err(nom::Err::Error(Error::new(input, ErrorKind::Verify))),
    }
}

/// A parser that maps an input slice to a UTF-8 string, such as [`ascii_alphanum_and_seps`] or [`non_empty_utf8`].
pub type StrParser = fn(&[u8]) -> IResult<&[u8], &str>;

/// Maps the entire input slice as a non-empty UTF-8 string.
///
/// # Errors
///
/// If the input slice is empty or isn't valid UTF-8, an error is returned.
#[inline]
pub fn non_empty_utf8(input: &[u8]) -> IResult<&[u8], &str> {
    if input.is_empty() {
        return Err(nom::Err::Error(Error::new(input, ErrorKind::NonEmpty)));
    }
    utf8(input)
}

/// Returns the longest input slice that contains only ASCII alphanumeric characters and "separators" as a UTF-8 string.
///
/// Separators are defined as spaces, underscores, hyphens, and periods.
///
/// # Errors
///
/// If the input slice doesn't at least one byte of valid characters, an error is returned.
#[inline]
pub fn ascii_alphanum_and_seps(input: &[u8]) -> IResult<&[u8], &str> {
    let valid_char = |c: u8| c.is_ascii_alphanumeric() || c == b' ' || c == b'_' || c == b'-' || c == b'.';
    unsafe_ascii_while1!(
        input,
        valid_char,
        "DogStatsD name bytes are ASCII before unchecked UTF-8 conversion"
    )
}

/// Extracts as many raw tags from the input slice as possible, up to the configured limit.
///
/// Tags can be limited by length as well as count. If a tag exceeds the maximum length, it is truncated. If the number
/// of tags exceeds the maximum count, the excess tags are dropped. Invalid UTF-8 is replaced with one U+FFFD character
/// per contiguous invalid byte run so downstream tag handling operates exclusively on valid UTF-8.
#[inline]
pub fn tags(config: &DogStatsDCodecConfiguration) -> impl Fn(&[u8]) -> IResult<&[u8], RawTags<'_>> {
    let max_tag_count = config.maximum_tag_count;
    let max_tag_len = config.maximum_tag_length;

    move |input| match simdutf8::basic::from_utf8(input) {
        Ok(tags) => Ok((&[], RawTags::new(tags, max_tag_count, max_tag_len))),
        Err(_) => Ok((
            &[],
            RawTags::from_owned(to_valid_utf8(input), max_tag_count, max_tag_len),
        )),
    }
}

fn to_valid_utf8(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len());
    let mut previous_chunk_was_invalid = false;

    for chunk in bytes.utf8_chunks() {
        if !chunk.valid().is_empty() {
            output.push_str(chunk.valid());
            previous_chunk_was_invalid = false;
        }
        if !chunk.invalid().is_empty() {
            if !previous_chunk_was_invalid {
                output.push('\u{FFFD}');
            }
            previous_chunk_was_invalid = true;
        }
    }

    output
}

/// Parses a Unix timestamp from the input slice.
///
/// # Errors
///
/// If the input slice isn't a valid unsigned 64-bit integer, an error is returned.
#[inline]
pub fn unix_timestamp(input: &[u8]) -> IResult<&[u8], u64> {
    parse_u64(input)
}

/// Parses Local Data from the input slice.
///
/// # Errors
///
/// If the input slice doesn't contain at least one byte of valid characters, an error is returned.
#[inline]
pub fn local_data(input: &[u8]) -> IResult<&[u8], &str> {
    // Local Data is only meant to be able to represent container IDs (which arelong hexadecimal strings), or in special
    // cases, the inode number of the cgroup controller that contains the container sending the metrics, where the value
    // will look like `in-<integer value>`.
    //
    // In some cases, it might contain _multiple_ of these values, separated by a comma.
    let valid_char = |c: u8| c.is_ascii_alphanumeric() || c == b'-' || c == b',';
    unsafe_ascii_while1!(
        input,
        valid_char,
        "DogStatsD local-data bytes are ASCII before unchecked UTF-8 conversion"
    )
}

/// Parses External Data from the input slice.
///
/// # Errors
///
/// If the input slice doesn't contain at least one byte of valid characters, an error is returned.
#[inline]
pub fn external_data(input: &[u8]) -> IResult<&[u8], &str> {
    // External Data is only meant to be able to represent origin information, which includes container names, pod UIDs,
    // and the like... which are constrained by the RFC 1123 definition of a DNS label: lowercase ASCII letters,
    // numbers, and hyphens.
    //
    // We don't go the full nine yards with enforcing the "starts with a letter and number" bit.. but we _do_ allow
    // commas since individual items in the External Data string are comma-separated.
    let valid_char = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b',';
    unsafe_ascii_while1!(
        input,
        valid_char,
        "DogStatsD external-data bytes are ASCII before unchecked UTF-8 conversion"
    )
}

/// Parses `OriginTagCardinality` from the input slice.
///
/// Unknown cardinality values are accepted and returned as `None` rather than failing the parse.
/// This matches the behavior of the core Datadog Agent, which silently ignores unrecognized values.
#[inline]
pub fn cardinality(input: &[u8]) -> IResult<&[u8], Option<OriginTagCardinality>> {
    let (remaining, raw_bytes) = all_consuming(preceded(tag(CARDINALITY_PREFIX), rest)).parse(input)?;

    // Use simdutf8 (consistent with other UTF-8 checks in this codec) for checked conversion.
    // Non-UTF-8 bytes are treated as an unrecognized value — return None so the frame continues
    // processing rather than hard-failing.
    let cardinality = simdutf8::basic::from_utf8(raw_bytes)
        .ok()
        .and_then(|s| OriginTagCardinality::try_from(s).ok());

    Ok((remaining, cardinality))
}

#[cfg(test)]
mod tests {
    use saluki_core::data_model::origin::OriginTagCardinality;

    use super::{cardinality, to_valid_utf8, CARDINALITY_PREFIX};

    fn card(s: &str) -> Vec<u8> {
        format!("{}{}", simdutf8::basic::from_utf8(CARDINALITY_PREFIX).unwrap(), s).into_bytes()
    }

    #[test]
    fn to_valid_utf8_replaces_each_contiguous_invalid_run_once() {
        let cases = [
            (b"ok".as_slice(), "ok"),
            (b"a\xff\xfeb".as_slice(), "a\u{FFFD}b"),
            (b"\xff\xff\xff".as_slice(), "\u{FFFD}"),
            (b"a\xffb\xffc".as_slice(), "a\u{FFFD}b\u{FFFD}c"),
            ("café".as_bytes(), "café"),
        ];

        for (input, expected) in cases {
            assert_eq!(to_valid_utf8(input), expected, "failed for {input:?}");
        }
    }

    #[test]
    fn cardinality_known_values() {
        let cases = [
            ("none", Some(OriginTagCardinality::None)),
            ("low", Some(OriginTagCardinality::Low)),
            ("orchestrator", Some(OriginTagCardinality::Orchestrator)),
            ("high", Some(OriginTagCardinality::High)),
        ];
        for (value, expected) in cases {
            let (_, result) = cardinality(&card(value)).expect("parse should succeed");
            assert_eq!(result, expected, "failed for '{}'", value);
        }
    }

    #[test]
    fn cardinality_unknown_value_returns_none() {
        // An unrecognized value should parse successfully and return None rather than
        // failing the parse and dropping the whole metric frame.
        let (_, result) = cardinality(&card("not-a-valid-cardinality")).expect("parse should succeed");
        assert_eq!(result, None);
    }

    #[test]
    fn cardinality_case_insensitive() {
        // Matching is case-insensitive to align with the core Datadog Agent (StringToTagCardinality
        // uses strings.ToLower). Wrong-case values should resolve to the correct cardinality.
        let cases = [
            ("LOW", Some(OriginTagCardinality::Low)),
            ("HIGH", Some(OriginTagCardinality::High)),
            ("Orchestrator", Some(OriginTagCardinality::Orchestrator)),
            ("NONE", Some(OriginTagCardinality::None)),
        ];
        for (value, expected) in cases {
            let (_, result) = cardinality(&card(value)).expect("parse should succeed");
            assert_eq!(result, expected, "failed for '{}'", value);
        }
    }

    #[test]
    fn cardinality_non_utf8_bytes_returns_none() {
        // Non-UTF-8 bytes after the prefix must not invoke undefined behavior; they should
        // be treated as an unrecognized value and return None. This is the bug that was fixed:
        // the previous implementation used from_utf8_unchecked which would cause UB here.
        let mut input = CARDINALITY_PREFIX.to_vec();
        input.extend_from_slice(&[0xff, 0xfe]);
        let (_, result) = cardinality(&input).expect("parse should succeed");
        assert_eq!(result, None);
    }
}
