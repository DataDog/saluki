//! Trace signature computation utilities.
//!
//! This module currently provides:
//! - a small FNV-1a 32-bit helper (used by probabilistic sampling)
//! - a signature newtype + compute helper (for score/TPS samplers)

use saluki_core::data_model::event::trace::{AttributeValue, AttributeValueExt, Span, Trace};
use stringtheory::MetaString;

use crate::common::datadog::{get_trace_env, MAX_HTTP_STATUS_CODE, MIN_HTTP_STATUS_CODE};

const OFFSET_32: u32 = 2166136261;
const PRIME_32: u32 = 16777619;
const KEY_HTTP_STATUS_CODE: &str = "http.status_code";
const KEY_ERROR_TYPE: &str = "error.type";

fn write_hash(mut hash: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        hash ^= b as u32;
        hash = hash.wrapping_mul(PRIME_32);
    }
    hash
}

pub(super) fn fnv1a_32_start(seed: &[u8]) -> u32 {
    write_hash(OFFSET_32, seed)
}

/// Continues an FNV-1a-32 hash from a precomputed state.
pub(super) fn fnv1a_32_continue(state: u32, bytes: &[u8]) -> u32 {
    write_hash(state, bytes)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub(super) struct Signature(pub(super) u64);

/// Service identifier for sampling rate lookups.
///
/// Represents a unique (service name, environment) pair used as a key
/// for storing and retrieving sampling rates in distributed sampling.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct ServiceSignature {
    name: MetaString,
    env: MetaString,
}

impl ServiceSignature {
    /// Creates a new ServiceSignature from name and environment.
    pub(super) fn new(name: impl Into<MetaString>, env: impl Into<MetaString>) -> Self {
        Self {
            name: name.into(),
            env: env.into(),
        }
    }

    pub(super) fn name(&self) -> &MetaString {
        &self.name
    }

    pub(super) fn env(&self) -> &str {
        &self.env
    }

    /// Computes FNV-1a hash matching Go's `ServiceSignature.Hash()`.
    ///
    /// The hash is computed over: `name + "," + env`
    pub(super) fn hash(&self) -> Signature {
        let mut h = OFFSET_32;
        h = write_hash(h, self.name.as_ref().as_bytes());
        h = write_hash(h, b",");
        h = write_hash(h, self.env.as_ref().as_bytes());
        Signature(h as u64)
    }
}

impl std::fmt::Display for ServiceSignature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "service:{},env:{}", self.name.as_ref(), self.env.as_ref())
    }
}

pub(super) fn compute_signature_with_root_and_env(trace: &Trace, root_idx: usize) -> Signature {
    // Mirrors datadog-agent/pkg/trace/sampler/signature.go:computeSignatureWithRootAndEnv.
    //
    // Signature based on the hash of (env, service, name, resource, is_error) for the root, plus the set of
    // (env, service, name, is_error) of each span.
    let spans = trace.spans();
    let Some(root) = spans.get(root_idx) else {
        return Signature(0);
    };

    let env = get_trace_env(trace, root_idx).map(|v| v.as_ref()).unwrap_or("");
    let root_hash = compute_span_hash(root, env, true);
    let mut span_hashes: Vec<u32> = spans.iter().map(|span| compute_span_hash(span, env, false)).collect();

    if span_hashes.is_empty() {
        return Signature(root_hash as u64);
    }

    // Sort, dedupe then merge all the hashes to build the signature.
    span_hashes.sort_unstable();
    span_hashes.dedup();

    let mut trace_hash = span_hashes[0] ^ root_hash;
    for &h in span_hashes.iter().skip(1) {
        trace_hash ^= h;
    }

    Signature(trace_hash as u64)
}

/// Compute a span hash for use in the rare sampler.
///
/// This uses `env=""` (the env is already encoded in the shard key via `ServiceSignature`) and
/// `with_resource=true` to maximize signature uniqueness.
pub(super) fn span_hash_for_rare(span: &Span) -> u32 {
    compute_span_hash(span, "", true)
}

/// Returns a numeric `http.status_code` as an integer, or `None` when the value is not a valid status code.
///
/// An integer value and a float with no fractional part both count. A valid code is from 100 to 599. The span hash
/// writes a numeric code as a four-byte integer and a string code as text, so the two forms hash differently. This is
/// fine because the sampler compares signatures only with other signatures it computed itself.
fn numeric_http_status_code(value: &AttributeValue) -> Option<u32> {
    let code = if let Some(int) = value.as_int() {
        u64::try_from(int).ok()?
    } else {
        let float = value.as_float()?;
        if float.fract() != 0.0 || float < 0.0 {
            return None;
        }
        // The cast saturates for values beyond `u64`, and such values fail the range check below.
        float as u64
    };
    (MIN_HTTP_STATUS_CODE..MAX_HTTP_STATUS_CODE)
        .contains(&code)
        .then_some(code as u32)
}

pub(super) fn compute_span_hash(span: &Span, env: &str, with_resource: bool) -> u32 {
    let mut h = OFFSET_32;
    h = write_hash(h, env.as_bytes());
    h = write_hash(h, span.service().as_bytes());
    h = write_hash(h, span.name().as_bytes());
    h = write_hash(h, &[span.error() as u8]);
    if with_resource {
        h = write_hash(h, span.resource().as_bytes());
    }
    if let Some(code) = span.attributes.get(KEY_HTTP_STATUS_CODE) {
        if let Some(text) = code.as_string() {
            h = write_hash(h, text.as_ref().as_bytes());
        } else if let Some(code) = numeric_http_status_code(code) {
            h = write_hash(h, &code.to_le_bytes());
        }
    }
    if let Some(typ) = span.attributes.get(KEY_ERROR_TYPE).and_then(AttributeValue::as_string) {
        h = write_hash(h, typ.as_ref().as_bytes());
    }
    h
}

#[cfg(test)]
mod tests {
    use saluki_core::data_model::event::trace::{AttributeValue, Span};
    use stringtheory::MetaString;

    use super::{compute_span_hash, fnv1a_32_continue, fnv1a_32_start, KEY_HTTP_STATUS_CODE};

    fn span_with_code(code: Option<AttributeValue>) -> Span {
        let mut span = Span::new(
            MetaString::from("svc"),
            MetaString::from("op"),
            MetaString::from("res"),
            MetaString::from("web"),
            1,
            0,
            0,
            1000,
            0,
        );
        if let Some(code) = code {
            span.attributes.insert(MetaString::from(KEY_HTTP_STATUS_CODE), code);
        }
        span
    }

    fn hash_of(code: Option<AttributeValue>) -> u32 {
        compute_span_hash(&span_with_code(code), "", true)
    }

    fn string_code(code: &str) -> AttributeValue {
        AttributeValue::String(MetaString::from(code))
    }

    #[test]
    fn numeric_codes_that_differ_have_different_hashes() {
        assert_ne!(
            hash_of(Some(AttributeValue::Int(200))),
            hash_of(Some(AttributeValue::Int(404)))
        );
        assert_ne!(
            hash_of(Some(AttributeValue::Float(200.0))),
            hash_of(Some(AttributeValue::Float(404.0)))
        );
    }

    #[test]
    fn numeric_code_changes_the_hash() {
        assert_ne!(hash_of(Some(AttributeValue::Int(200))), hash_of(None));
    }

    #[test]
    fn int_and_whole_float_codes_hash_the_same() {
        assert_eq!(
            hash_of(Some(AttributeValue::Int(200))),
            hash_of(Some(AttributeValue::Float(200.0)))
        );
        assert_eq!(
            hash_of(Some(AttributeValue::Int(599))),
            hash_of(Some(AttributeValue::Float(599.0)))
        );
    }

    #[test]
    fn invalid_numeric_codes_are_ignored() {
        let no_code = hash_of(None);
        for code in [
            AttributeValue::Float(200.5),
            AttributeValue::Float(f64::NAN),
            AttributeValue::Float(f64::INFINITY),
            AttributeValue::Float(f64::NEG_INFINITY),
            AttributeValue::Float(-200.0),
            AttributeValue::Float(600.0),
            AttributeValue::Float(1e30),
            AttributeValue::Int(-200),
            AttributeValue::Int(0),
            AttributeValue::Int(99),
            AttributeValue::Int(600),
            AttributeValue::Int(i64::MAX),
            AttributeValue::Int(i64::MIN),
        ] {
            assert_eq!(hash_of(Some(code.clone())), no_code, "{code:?} must not be hashed");
        }
    }

    #[test]
    fn string_codes_are_hashed_as_text() {
        assert_eq!(hash_of(Some(string_code("200"))), hash_of(Some(string_code("200"))));
        assert_ne!(hash_of(Some(string_code("200"))), hash_of(Some(string_code("404"))));
        assert_ne!(hash_of(Some(string_code("200"))), hash_of(None));
    }

    #[test]
    fn numeric_code_hash_is_the_fnv_of_its_little_endian_bytes() {
        let mut expected = fnv1a_32_start(b"");
        for bytes in [&b"svc"[..], b"op", &[0u8], b"res", &200u32.to_le_bytes()] {
            expected = fnv1a_32_continue(expected, bytes);
        }
        assert_eq!(hash_of(Some(AttributeValue::Int(200))), expected);
    }

    #[test]
    fn string_code_hash_is_the_fnv_of_its_text() {
        // Hash the fields by hand: service, name, error flag, resource, then the status code text.
        let mut expected = fnv1a_32_start(b"");
        for bytes in [&b"svc"[..], b"op", &[0u8], b"res", b"200"] {
            expected = fnv1a_32_continue(expected, bytes);
        }
        assert_eq!(hash_of(Some(string_code("200"))), expected);
    }
}
