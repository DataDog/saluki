//! The serialization of an `f64` that keeps NaN and each infinity apart.
//!
//! JSON has no number for NaN or an infinity, and `serde_json` writes each of them as `null`. So this module writes a
//! finite value as a number, and any other value as the string `"NaN"`, `"Infinity"` or `"-Infinity"`. It reads a
//! number or one of these strings, and nothing else: `null` is an error.
//!
//! Use it on a field with `#[serde(with = "ddsketch::agent::non_finite")]`.

use std::fmt;

use serde::de::{self, Deserializer, Visitor};
use serde::Serializer;

const NAN: &str = "NaN";
const INFINITY: &str = "Infinity";
const NEG_INFINITY: &str = "-Infinity";

/// Serializes a finite `value` as a number, and any other value as its string.
///
/// # Errors
///
/// Returns an error if the serializer does.
pub fn serialize<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    if value.is_nan() {
        serializer.serialize_str(NAN)
    } else if *value == f64::INFINITY {
        serializer.serialize_str(INFINITY)
    } else if *value == f64::NEG_INFINITY {
        serializer.serialize_str(NEG_INFINITY)
    } else {
        serializer.serialize_f64(*value)
    }
}

/// Deserializes a number, or the string of a value that is not finite. Any other value is an error.
///
/// # Errors
///
/// Returns an error if the input is neither a number nor one of the strings `"NaN"`, `"Infinity"` and `"-Infinity"`.
pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    deserializer.deserialize_any(NumberOrName)
}

struct NumberOrName;

impl Visitor<'_> for NumberOrName {
    type Value = f64;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "a number, or \"{}\", \"{}\" or \"{}\"",
            NAN, INFINITY, NEG_INFINITY
        )
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<f64, E> {
        Ok(value)
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<f64, E> {
        Ok(value as f64)
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<f64, E> {
        Ok(value as f64)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<f64, E> {
        match value {
            NAN => Ok(f64::NAN),
            INFINITY => Ok(f64::INFINITY),
            NEG_INFINITY => Ok(f64::NEG_INFINITY),
            _ => Err(E::invalid_value(de::Unexpected::Str(value), &self)),
        }
    }
}
