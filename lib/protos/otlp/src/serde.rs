//! The OTLP JSON encoding of the generated types.
//!
//! OTLP JSON is the protobuf JSON mapping, with trace and span identifiers in hex. The build script derives serde on
//! every message and `oneof`, and points the fields at the helpers here. Only the generated code calls the helpers, so
//! they are private to the crate. Decoding follows what the OpenTelemetry
//! Collector's `pdata` accepts:
//!
//! - A field takes its JSON name or its proto name. Unknown fields are ignored.
//! - An integer is a JSON number or a string of a decimal integer. Encoding writes 64-bit integers as strings.
//! - A `double` is a JSON number or a string, such as `"NaN"` or `"Infinity"`.
//! - An enum is its number, or the name of a value.
//! - `bytes` are standard base64. A trace or span identifier is hex, of its exact length, or empty.
//! - `null` gives the default of a string, a message, or a repeated field, and of an element of a repeated field.
//! - When an object has more than one variant of a `oneof`, the last one wins.

use std::fmt;
use std::marker::PhantomData;
use std::str::FromStr;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, IgnoredAny, IntoDeserializer, MapAccess,
    Unexpected, VariantAccess, Visitor,
};
use serde::{Deserialize, Serialize, Serializer};

use crate::opentelemetry::proto::logs::v1::SeverityNumber;
use crate::opentelemetry::proto::metrics::v1::AggregationTemporality;
use crate::opentelemetry::proto::trace::v1::{span::SpanKind, status::StatusCode};

/// Decodes an OTLP JSON body.
///
/// `null` gives the default. Like the Collector, this reads one JSON value and ignores the bytes after it.
///
/// # Errors
///
/// If the body is not JSON, or does not match the OTLP JSON form of `T`, an error is returned.
pub fn from_json_slice<T: DeserializeOwned + Default>(body: &[u8]) -> Result<T, serde_json::Error> {
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    Option::<T>::deserialize(&mut deserializer).map(Option::unwrap_or_default)
}

/// Returns `true` if `value` is the default, which the protobuf JSON mapping leaves out.
pub(crate) fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// An integer type of a protobuf field.
pub(crate) trait ProtoInt: Copy + fmt::Display + FromStr + TryFrom<i64> + TryFrom<u64> {
    /// Whether the type is signed. A string of an unsigned integer can't start with `+`.
    const SIGNED: bool;

    /// Encodes the integer: a 64-bit integer as a string, and a 32-bit integer as a number.
    fn serialize_json<S: Serializer>(self, serializer: S) -> Result<S::Ok, S::Error>;
}

macro_rules! proto_int {
    ($ty:ty, $signed:expr, |$value:ident, $serializer:ident| $serialize:expr) => {
        impl ProtoInt for $ty {
            const SIGNED: bool = $signed;

            fn serialize_json<S: Serializer>(self, $serializer: S) -> Result<S::Ok, S::Error> {
                let $value = self;
                $serialize
            }
        }
    };
}

proto_int!(i32, true, |value, serializer| serializer.serialize_i32(value));
proto_int!(u32, false, |value, serializer| serializer.serialize_u32(value));
proto_int!(i64, true, |value, serializer| serializer.collect_str(&value));
proto_int!(u64, false, |value, serializer| serializer.collect_str(&value));

/// An integer in the OTLP JSON encoding.
struct Int<T>(T);

impl<T: ProtoInt> Serialize for Int<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize_json(serializer)
    }
}

impl<'de, T: ProtoInt> Deserialize<'de> for Int<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IntVisitor<T>(PhantomData<T>);

        impl<T: ProtoInt> Visitor<'_> for IntVisitor<T> {
            type Value = Int<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                write!(formatter, "an integer in range, or a string of one")
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                T::try_from(value)
                    .map(Int)
                    .map_err(|_| E::invalid_value(Unexpected::Signed(value), &self))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                T::try_from(value)
                    .map(Int)
                    .map_err(|_| E::invalid_value(Unexpected::Unsigned(value), &self))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                let invalid = || E::invalid_value(Unexpected::Str(value), &self);
                if !T::SIGNED && value.starts_with('+') {
                    return Err(invalid());
                }
                value.parse().map(Int).map_err(|_| invalid())
            }
        }

        deserializer.deserialize_any(IntVisitor(PhantomData))
    }
}

pub(crate) fn serialize_proto_int<T: ProtoInt, S: Serializer>(value: &T, serializer: S) -> Result<S::Ok, S::Error> {
    value.serialize_json(serializer)
}

pub(crate) fn deserialize_proto_int<'de, T: ProtoInt, D: Deserializer<'de>>(deserializer: D) -> Result<T, D::Error> {
    Int::deserialize(deserializer).map(|Int(value)| value)
}

pub(crate) fn serialize_proto_repeated_int<T: ProtoInt, S: Serializer>(
    values: &[T], serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(values.iter().copied().map(Int))
}

pub(crate) fn deserialize_proto_repeated_int<'de, T: ProtoInt, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    let values = Option::<Vec<Int<T>>>::deserialize(deserializer)?.unwrap_or_default();
    Ok(values.into_iter().map(|Int(value)| value).collect())
}

/// A `double` in the OTLP JSON encoding.
struct Float(f64);

impl Serialize for Float {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            value if value.is_nan() => serializer.serialize_str("NaN"),
            f64::INFINITY => serializer.serialize_str("Infinity"),
            f64::NEG_INFINITY => serializer.serialize_str("-Infinity"),
            value => serializer.serialize_f64(value),
        }
    }
}

impl<'de> Deserialize<'de> for Float {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FloatVisitor;

        impl Visitor<'_> for FloatVisitor {
            type Value = Float;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                write!(formatter, "a number, or a string of one")
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                Ok(Float(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(Float(value as f64))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                Ok(Float(value as f64))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                let invalid = || E::invalid_value(Unexpected::Str(value), &self);
                let parsed = f64::from_str(value).map_err(|_| invalid())?;

                // `f64::from_str` rounds a number out of range to an infinity, where the Collector fails it.
                let unsigned = value.strip_prefix(['+', '-']).unwrap_or(value);
                let infinity = unsigned.eq_ignore_ascii_case("inf") || unsigned.eq_ignore_ascii_case("infinity");
                if parsed.is_infinite() && !infinity {
                    return Err(invalid());
                }
                Ok(Float(parsed))
            }
        }

        deserializer.deserialize_any(FloatVisitor)
    }
}

pub(crate) fn serialize_proto_float<S: Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
    Float(*value).serialize(serializer)
}

pub(crate) fn deserialize_proto_float<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    Float::deserialize(deserializer).map(|Float(value)| value)
}

pub(crate) fn serialize_proto_optional_float<S: Serializer>(
    value: &Option<f64>, serializer: S,
) -> Result<S::Ok, S::Error> {
    value.map(Float).serialize(serializer)
}

pub(crate) fn deserialize_proto_optional_float<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<f64>, D::Error> {
    deserialize_proto_float(deserializer).map(Some)
}

pub(crate) fn serialize_proto_repeated_float<S: Serializer>(values: &[f64], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(values.iter().copied().map(Float))
}

pub(crate) fn deserialize_proto_repeated_float<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<f64>, D::Error> {
    let values = Option::<Vec<Float>>::deserialize(deserializer)?.unwrap_or_default();
    Ok(values.into_iter().map(|Float(value)| value).collect())
}

/// A protobuf enum that a field holds as an `i32`.
pub(crate) trait ProtoEnum {
    /// Returns the number of the value named `name`, or `None` if no value has that name.
    fn number_of(name: &str) -> Option<i32>;
}

macro_rules! proto_enum {
    ($($ty:ty),* $(,)?) => {
        $(
            impl ProtoEnum for $ty {
                fn number_of(name: &str) -> Option<i32> {
                    <$ty>::from_str_name(name).map(|value| value as i32)
                }
            }
        )*
    };
}

proto_enum!(SpanKind, StatusCode, SeverityNumber, AggregationTemporality);

/// Decodes an enum field: a number, kept even when no value has it, or the exact name of a value.
pub(crate) fn deserialize_proto_enum<'de, E: ProtoEnum, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<i32, D::Error> {
    struct EnumVisitor<E>(PhantomData<E>);

    impl<E: ProtoEnum> Visitor<'_> for EnumVisitor<E> {
        type Value = i32;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            write!(formatter, "an enum number, or the name of an enum value")
        }

        fn visit_i64<R: de::Error>(self, value: i64) -> Result<i32, R> {
            i32::try_from(value).map_err(|_| R::invalid_value(Unexpected::Signed(value), &self))
        }

        fn visit_u64<R: de::Error>(self, value: u64) -> Result<i32, R> {
            i32::try_from(value).map_err(|_| R::invalid_value(Unexpected::Unsigned(value), &self))
        }

        fn visit_str<R: de::Error>(self, value: &str) -> Result<i32, R> {
            E::number_of(value).ok_or_else(|| R::invalid_value(Unexpected::Str(value), &self))
        }
    }

    deserializer.deserialize_any(EnumVisitor::<E>(PhantomData))
}

pub(crate) fn serialize_proto_bytes<S: Serializer>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&STANDARD.encode(value))
}

pub(crate) fn deserialize_proto_bytes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    struct BytesVisitor;

    impl Visitor<'_> for BytesVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            write!(formatter, "a string of standard base64")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<u8>, E> {
            STANDARD
                .decode(value)
                .map_err(|_| E::invalid_value(Unexpected::Str(value), &self))
        }
    }

    deserializer.deserialize_str(BytesVisitor)
}

pub(crate) fn serialize_proto_id<S: Serializer>(value: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&faster_hex::hex_string(value))
}

/// Decodes an identifier of `N` bytes: an empty string, or exactly `2 * N` hex digits in either case.
pub(crate) fn deserialize_proto_id<'de, const N: usize, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<u8>, D::Error> {
    struct IdVisitor<const N: usize>;

    impl<const N: usize> Visitor<'_> for IdVisitor<N> {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            write!(formatter, "an empty string, or a string of {} hex digits", 2 * N)
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<u8>, E> {
            if value.is_empty() {
                return Ok(Vec::new());
            }
            if value.len() != 2 * N {
                return Err(E::invalid_length(value.len(), &self));
            }
            faster_hex::hex_decode_vec(value.as_bytes()).map_err(|_| E::invalid_value(Unexpected::Str(value), &self))
        }
    }

    deserializer.deserialize_str(IdVisitor::<N>)
}

/// Decodes a string field, where `null` gives an empty string.
pub(crate) fn deserialize_proto_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Option::<String>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// Decodes a message that is a `oneof` variant, where `null` gives the default message.
pub(crate) fn deserialize_proto_message<'de, T: Deserialize<'de> + Default, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// Decodes a repeated field of strings or messages, where `null` gives an empty list, and a `null` element gives the
/// default element.
pub(crate) fn deserialize_proto_repeated<'de, T: Deserialize<'de> + Default, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    let values = Option::<Vec<Option<T>>>::deserialize(deserializer)?.unwrap_or_default();
    Ok(values.into_iter().map(Option::unwrap_or_default).collect())
}

/// Decodes a `oneof` from the fields of its parent object.
///
/// Each variant of the `oneof` is a field of the parent. When more than one is present, the last one wins. An error in a
/// variant fails the whole object. With no variant, the `oneof` is empty.
///
/// serde's own decoding of a flattened `Option` would turn an error inside a variant into `None`, and would take the
/// first variant.
pub(crate) fn deserialize_proto_oneof<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    struct OneofVisitor<T> {
        variants: &'static [&'static str],
        marker: PhantomData<T>,
    }

    impl<'de, T: Deserialize<'de>> Visitor<'de> for OneofVisitor<T> {
        type Value = Option<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            write!(formatter, "an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Option<T>, A::Error> {
            let mut value = None;
            while let Some(variant) = map.next_key_seed(VariantName(self.variants))? {
                match variant {
                    Some(variant) => {
                        value = Some(map.next_value_seed(VariantValue {
                            variant,
                            marker: PhantomData,
                        })?)
                    }
                    None => {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Ok(value)
        }
    }

    deserializer.deserialize_map(OneofVisitor {
        variants: variant_names::<T>(),
        marker: PhantomData,
    })
}

/// Returns the variant names of the enum `T`, aliases included, as serde derive passes them to `deserialize_enum`.
fn variant_names<'de, T: Deserialize<'de>>() -> &'static [&'static str] {
    /// The error of [`VariantNames`]. It holds the names, so that the capture doesn't allocate.
    #[derive(Debug)]
    struct Captured(&'static [&'static str]);

    impl fmt::Display for Captured {
        fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            write!(formatter, "captured the variant names")
        }
    }

    impl std::error::Error for Captured {}

    impl de::Error for Captured {
        fn custom<M: fmt::Display>(_message: M) -> Self {
            Self(&[])
        }
    }

    /// A deserializer that fails every call, and fails `deserialize_enum` with the variant names.
    struct VariantNames;

    impl<'de> Deserializer<'de> for VariantNames {
        type Error = Captured;

        fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Captured> {
            Err(Captured(&[]))
        }

        fn deserialize_enum<V: Visitor<'de>>(
            self, _name: &'static str, variants: &'static [&'static str], _visitor: V,
        ) -> Result<V::Value, Captured> {
            Err(Captured(variants))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit
            unit_struct newtype_struct seq tuple tuple_struct map struct identifier ignored_any
        }
    }

    match T::deserialize(VariantNames) {
        Ok(_) => &[],
        Err(Captured(variants)) => variants,
    }
}

/// Reads a key of an object, and returns the variant name that it matches, if any.
struct VariantName(&'static [&'static str]);

impl<'de> DeserializeSeed<'de> for VariantName {
    type Value = Option<&'static str>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl Visitor<'_> for VariantName {
    type Value = Option<&'static str>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "a field name")
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        Ok(self.0.iter().copied().find(|variant| *variant == value))
    }
}

/// Decodes the value of the field named `variant` as that variant of the enum `T`.
struct VariantValue<T> {
    variant: &'static str,
    marker: PhantomData<T>,
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for VariantValue<T> {
    type Value = T;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<T, D::Error> {
        T::deserialize(VariantDeserializer {
            variant: self.variant,
            value: deserializer,
        })
    }
}

/// A deserializer of an externally tagged enum, from the name of its variant and a deserializer of its value.
struct VariantDeserializer<D> {
    variant: &'static str,
    value: D,
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for VariantDeserializer<D> {
    type Error = D::Error;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, D::Error> {
        visitor.visit_enum(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes byte_buf option unit
        unit_struct newtype_struct seq tuple tuple_struct map struct enum identifier ignored_any
    }
}

impl<'de, D: Deserializer<'de>> EnumAccess<'de> for VariantDeserializer<D> {
    type Error = D::Error;
    type Variant = VariantContent<D>;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self::Variant), D::Error> {
        let variant = seed.deserialize(self.variant.into_deserializer())?;
        Ok((variant, VariantContent(self.value)))
    }
}

/// A deserializer of the value of a `oneof` variant, which is always a newtype variant.
struct VariantContent<D>(D);

impl<'de, D: Deserializer<'de>> VariantAccess<'de> for VariantContent<D> {
    type Error = D::Error;

    fn unit_variant(self) -> Result<(), D::Error> {
        Err(de::Error::invalid_type(Unexpected::UnitVariant, &"a oneof variant"))
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, D::Error> {
        seed.deserialize(self.0)
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, D::Error> {
        self.0.deserialize_seq(visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self, _fields: &'static [&'static str], visitor: V,
    ) -> Result<V::Value, D::Error> {
        self.0.deserialize_map(visitor)
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Debug;

    use super::*;
    use crate::google::rpc::Status;
    use crate::opentelemetry::proto::collector::logs::v1::{
        ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse,
    };
    use crate::opentelemetry::proto::collector::metrics::v1::{
        ExportMetricsPartialSuccess, ExportMetricsServiceRequest, ExportMetricsServiceResponse,
    };
    use crate::opentelemetry::proto::collector::trace::v1::{
        ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
    };
    use crate::opentelemetry::proto::common::v1::{any_value, AnyValue, KeyValue};
    use crate::opentelemetry::proto::logs::v1::LogRecord;
    use crate::opentelemetry::proto::metrics::v1::{metric, number_data_point, Exemplar, Metric, NumberDataPoint};
    use crate::opentelemetry::proto::trace::v1::{span, Span};

    const TRACE_ID: &str = "0102030405060708090a0b0c0d0e0f10";
    const TRACE_ID_BYTES: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    const SPAN_ID: &str = "a1a2a3a4a5a6a7a8";
    const SPAN_ID_BYTES: [u8; 8] = [0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8];

    fn decode<T: DeserializeOwned + Default>(json: &str) -> Result<T, String> {
        from_json_slice(json.as_bytes()).map_err(|error| error.to_string())
    }

    /// Checks that each JSON object of `cases` decodes to its expected value, or fails if it has none.
    fn check<T: DeserializeOwned + Default + Debug, V: PartialEq + Debug>(
        cases: &[(&str, Option<V>)], read: impl Fn(T) -> V,
    ) {
        for (json, expected) in cases {
            let decoded = decode::<T>(json);
            match expected {
                Some(expected) => {
                    let decoded = decoded.unwrap_or_else(|error| panic!("{json} should decode: {error}"));
                    assert_eq!(&read(decoded), expected, "{json}");
                }
                None => assert!(decoded.is_err(), "{json} should not decode: {decoded:?}"),
            }
        }
    }

    #[test]
    fn decodes_a_request_of_each_signal() {
        let metrics: ExportMetricsServiceRequest = decode(&format!(
            r#"{{"resourceMetrics":[{{
                "resource":{{"attributes":[{{"key":"service.name","value":{{"stringValue":"svc"}}}}]}},
                "scopeMetrics":[{{"scope":{{"name":"scope"}},"metrics":[
                    {{"name":"gauge","gauge":{{"dataPoints":[{{"timeUnixNano":"10","asDouble":1.5,
                        "exemplars":[{{"traceId":"{TRACE_ID}","spanId":"{SPAN_ID}","asInt":"2"}}]}}]}}}},
                    {{"name":"sum","sum":{{"aggregationTemporality":"AGGREGATION_TEMPORALITY_DELTA","isMonotonic":true,
                        "dataPoints":[{{"asInt":"7"}}]}}}},
                    {{"name":"histogram","histogram":{{"aggregationTemporality":2,
                        "dataPoints":[{{"count":"3","sum":6,"bucketCounts":["1",2],"explicitBounds":[1.0,"2.5"]}}]}}}}
                ]}}]
            }}]}}"#
        ))
        .unwrap();
        let resource = &metrics.resource_metrics[0];
        let attribute = &resource.resource.as_ref().unwrap().attributes[0];
        assert_eq!(attribute.key, "service.name");
        assert_eq!(
            attribute.value.as_ref().unwrap().value,
            Some(any_value::Value::StringValue("svc".into()))
        );
        let scope = &resource.scope_metrics[0];
        assert_eq!(scope.scope.as_ref().unwrap().name, "scope");
        let [gauge, sum, histogram] = &scope.metrics[..] else {
            panic!("there should be three metrics");
        };
        let Some(metric::Data::Gauge(gauge)) = &gauge.data else {
            panic!("the first metric should be a gauge");
        };
        let point = &gauge.data_points[0];
        assert_eq!(point.time_unix_nano, 10);
        assert_eq!(point.value, Some(number_data_point::Value::AsDouble(1.5)));
        assert_eq!(point.exemplars[0].trace_id, TRACE_ID_BYTES);
        assert_eq!(point.exemplars[0].span_id, SPAN_ID_BYTES);
        assert_eq!(
            point.exemplars[0].value,
            Some(crate::opentelemetry::proto::metrics::v1::exemplar::Value::AsInt(2))
        );
        let Some(metric::Data::Sum(sum)) = &sum.data else {
            panic!("the second metric should be a sum");
        };
        assert_eq!(sum.aggregation_temporality, 1);
        assert!(sum.is_monotonic);
        assert_eq!(sum.data_points[0].value, Some(number_data_point::Value::AsInt(7)));
        let Some(metric::Data::Histogram(histogram)) = &histogram.data else {
            panic!("the third metric should be a histogram");
        };
        assert_eq!(histogram.aggregation_temporality, 2);
        let point = &histogram.data_points[0];
        assert_eq!((point.count, point.sum), (3, Some(6.0)));
        assert_eq!(point.bucket_counts, [1, 2]);
        assert_eq!(point.explicit_bounds, [1.0, 2.5]);

        let logs: ExportLogsServiceRequest = decode(&format!(
            r#"{{"resourceLogs":[{{"scopeLogs":[{{"logRecords":[{{
                "timeUnixNano":"5","severityNumber":"SEVERITY_NUMBER_WARN","severityText":"WARN",
                "body":{{"kvlistValue":{{"values":[{{"key":"k","value":{{"bytesValue":"aGk="}}}}]}}}},
                "traceId":"{TRACE_ID}","spanId":"{SPAN_ID}","flags":1
            }}]}}]}}]}}"#
        ))
        .unwrap();
        let record = &logs.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(record.time_unix_nano, 5);
        assert_eq!(record.severity_number, SeverityNumber::Warn as i32);
        assert_eq!(record.severity_text, "WARN");
        assert_eq!(record.trace_id, TRACE_ID_BYTES);
        assert_eq!(record.span_id, SPAN_ID_BYTES);
        assert_eq!(record.flags, 1);
        let Some(any_value::Value::KvlistValue(body)) = &record.body.as_ref().unwrap().value else {
            panic!("the body should be a key-value list");
        };
        assert_eq!(
            body.values[0].value.as_ref().unwrap().value,
            Some(any_value::Value::BytesValue(b"hi".to_vec()))
        );

        let traces: ExportTraceServiceRequest = decode(&format!(
            r#"{{"resourceSpans":[{{"scopeSpans":[{{"spans":[{{
                "traceId":"{TRACE_ID}","spanId":"{SPAN_ID}","parentSpanId":"{SPAN_ID}","name":"op",
                "kind":"SPAN_KIND_SERVER","startTimeUnixNano":"1","endTimeUnixNano":2,
                "events":[{{"name":"event","timeUnixNano":"3"}}],
                "links":[{{"traceId":"{TRACE_ID}","spanId":"{SPAN_ID}"}}],
                "status":{{"code":"STATUS_CODE_ERROR","message":"failed"}}
            }}]}}]}}]}}"#
        ))
        .unwrap();
        let span = &traces.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(span.trace_id, TRACE_ID_BYTES);
        assert_eq!(span.span_id, SPAN_ID_BYTES);
        assert_eq!(span.parent_span_id, SPAN_ID_BYTES);
        assert_eq!(span.name, "op");
        assert_eq!(span.kind, SpanKind::Server as i32);
        assert_eq!((span.start_time_unix_nano, span.end_time_unix_nano), (1, 2));
        assert_eq!(span.events[0].name, "event");
        assert_eq!(span.events[0].time_unix_nano, 3);
        assert_eq!(span.links[0].trace_id, TRACE_ID_BYTES);
        assert_eq!(span.links[0].span_id, SPAN_ID_BYTES);
        let status = span.status.as_ref().unwrap();
        assert_eq!(status.code, StatusCode::Error as i32);
        assert_eq!(status.message, "failed");
    }

    #[test]
    fn decodes_integers_from_numbers_and_decimal_strings() {
        // A `fixed64`.
        check::<NumberDataPoint, _>(
            &[
                (r#"{"timeUnixNano":5}"#, Some(5)),
                (r#"{"timeUnixNano":"5"}"#, Some(5)),
                (r#"{"timeUnixNano":"18446744073709551615"}"#, Some(u64::MAX)),
                (r#"{"timeUnixNano":"18446744073709551616"}"#, None),
                (r#"{"timeUnixNano":"+1"}"#, None),
                (r#"{"timeUnixNano":-1}"#, None),
                (r#"{"timeUnixNano":1.0}"#, None),
                (r#"{"timeUnixNano":1e3}"#, None),
                (r#"{"timeUnixNano":"1.0"}"#, None),
                (r#"{"timeUnixNano":"x"}"#, None),
                (r#"{"timeUnixNano":""}"#, None),
            ],
            |point| point.time_unix_nano,
        );
        // An `sfixed64`.
        check::<NumberDataPoint, _>(
            &[
                (r#"{"asInt":-3}"#, Some(-3)),
                (r#"{"asInt":"-3"}"#, Some(-3)),
                (r#"{"asInt":"+5"}"#, Some(5)),
                (r#"{"asInt":"9223372036854775807"}"#, Some(i64::MAX)),
                (r#"{"asInt":"9223372036854775808"}"#, None),
                (r#"{"asInt":9223372036854775808}"#, None),
                (r#"{"asInt":1.5}"#, None),
            ],
            |point| match point.value {
                Some(number_data_point::Value::AsInt(value)) => value,
                other => panic!("the point should hold an integer, not {other:?}"),
            },
        );
        // A `fixed32`.
        check::<NumberDataPoint, _>(
            &[
                (r#"{"flags":"7"}"#, Some(7)),
                (r#"{"flags":4294967295}"#, Some(u32::MAX)),
                (r#"{"flags":4294967296}"#, None),
                (r#"{"flags":"+1"}"#, None),
            ],
            |point| point.flags,
        );
        // An `int32`.
        check::<Status, _>(
            &[
                (r#"{"code":"-3"}"#, Some(-3)),
                (r#"{"code":"+3"}"#, Some(3)),
                (r#"{"code":2147483648}"#, None),
            ],
            |status| status.code,
        );
    }

    #[test]
    fn decodes_doubles_from_numbers_and_strings() {
        check::<NumberDataPoint, _>(
            &[
                (r#"{"asDouble":1.5}"#, Some(1.5)),
                (r#"{"asDouble":2}"#, Some(2.0)),
                (r#"{"asDouble":"1.5"}"#, Some(1.5)),
                (r#"{"asDouble":"Infinity"}"#, Some(f64::INFINITY)),
                (r#"{"asDouble":"-Infinity"}"#, Some(f64::NEG_INFINITY)),
                (r#"{"asDouble":"iNf"}"#, Some(f64::INFINITY)),
                (r#"{"asDouble":"1e400"}"#, None),
                (r#"{"asDouble":1e400}"#, None),
                (r#"{"asDouble":"x"}"#, None),
                (r#"{"asDouble":null}"#, None),
                // The Collector takes Go syntax here. Protobuf JSON doesn't allow it, and ADP refuses it.
                (r#"{"asDouble":"0x1p-2"}"#, None),
                (r#"{"asDouble":"1_000.5"}"#, None),
            ],
            |point| match point.value {
                Some(number_data_point::Value::AsDouble(value)) => value,
                other => panic!("the point should hold a double, not {other:?}"),
            },
        );

        let point: NumberDataPoint = decode(r#"{"asDouble":"NaN"}"#).unwrap();
        assert!(matches!(point.value, Some(number_data_point::Value::AsDouble(value)) if value.is_nan()));
    }

    #[test]
    fn decodes_enums_from_numbers_and_names() {
        check::<Span, _>(
            &[
                (r#"{"kind":2}"#, Some(SpanKind::Server as i32)),
                (r#"{"kind":"SPAN_KIND_SERVER"}"#, Some(SpanKind::Server as i32)),
                (r#"{"kind":99}"#, Some(99)),
                (r#"{"kind":"SPAN_KIND_BOGUS"}"#, None),
                (r#"{"kind":"span_kind_server"}"#, None),
                (r#"{"kind":"2"}"#, None),
                (r#"{"kind":1.5}"#, None),
                (r#"{"kind":null}"#, None),
            ],
            |span| span.kind,
        );
    }

    #[test]
    fn decodes_proto_names_of_fields_and_oneof_variants() {
        let request: ExportTraceServiceRequest = decode(&format!(
            r#"{{"resource_spans":[{{"scope_spans":[{{"spans":[{{
                "trace_id":"{TRACE_ID}","start_time_unix_nano":"4",
                "attributes":[{{"key":"k","value":{{"int_value":"9"}}}}]
            }}]}}]}}]}}"#
        ))
        .unwrap();
        let span = &request.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(span.trace_id, TRACE_ID_BYTES);
        assert_eq!(span.start_time_unix_nano, 4);
        assert_eq!(
            span.attributes[0].value.as_ref().unwrap().value,
            Some(any_value::Value::IntValue(9))
        );

        let point: NumberDataPoint = decode(r#"{"as_double":1.5}"#).unwrap();
        assert_eq!(point.value, Some(number_data_point::Value::AsDouble(1.5)));
    }

    #[test]
    fn decodes_hex_identifiers_of_their_exact_length() {
        let trace_id_cases = [
            (format!(r#"{{"traceId":"{TRACE_ID}"}}"#), Some(TRACE_ID_BYTES.to_vec())),
            (
                format!(r#"{{"traceId":"{}"}}"#, TRACE_ID.to_uppercase()),
                Some(TRACE_ID_BYTES.to_vec()),
            ),
            (r#"{"traceId":""}"#.to_string(), Some(Vec::new())),
            (format!(r#"{{"traceId":"{}"}}"#, &TRACE_ID[2..]), None),
            (format!(r#"{{"traceId":"{TRACE_ID}00"}}"#), None),
            (format!(r#"{{"traceId":"{}zz"}}"#, &TRACE_ID[2..]), None),
            (r#"{"traceId":"AQIDBAUGBwgJCgsMDQ4PEA=="}"#.to_string(), None),
            (r#"{"traceId":null}"#.to_string(), None),
        ];
        let span_id_cases = [
            (format!(r#"{{"spanId":"{SPAN_ID}"}}"#), Some(SPAN_ID_BYTES.to_vec())),
            (r#"{"spanId":""}"#.to_string(), Some(Vec::new())),
            (format!(r#"{{"spanId":"{TRACE_ID}"}}"#), None),
            (r#"{"spanId":"oaKjpKWmp6g="}"#.to_string(), None),
        ];
        let parent_span_id_cases = span_id_cases
            .iter()
            .map(|(json, expected)| (json.replace("spanId", "parentSpanId"), expected.clone()))
            .collect::<Vec<_>>();
        fn as_str(cases: &[(String, Option<Vec<u8>>)]) -> Vec<(&str, Option<Vec<u8>>)> {
            cases
                .iter()
                .map(|(json, expected)| (json.as_str(), expected.clone()))
                .collect()
        }

        check::<Span, _>(&as_str(&trace_id_cases), |span| span.trace_id);
        check::<Span, _>(&as_str(&span_id_cases), |span| span.span_id);
        check::<Span, _>(&as_str(&parent_span_id_cases), |span| span.parent_span_id);
        check::<span::Link, _>(&as_str(&trace_id_cases), |link| link.trace_id);
        check::<span::Link, _>(&as_str(&span_id_cases), |link| link.span_id);
        check::<LogRecord, _>(&as_str(&trace_id_cases), |record| record.trace_id);
        check::<LogRecord, _>(&as_str(&span_id_cases), |record| record.span_id);
        check::<Exemplar, _>(&as_str(&trace_id_cases), |exemplar| exemplar.trace_id);
        check::<Exemplar, _>(&as_str(&span_id_cases), |exemplar| exemplar.span_id);
    }

    #[test]
    fn decodes_bytes_from_standard_padded_base64() {
        check::<AnyValue, _>(
            &[
                (r#"{"bytesValue":"aGk/"}"#, Some(b"hi?".to_vec())),
                (r#"{"bytesValue":""}"#, Some(Vec::new())),
                (r#"{"bytesValue":"aGk_"}"#, None),
                (r#"{"bytesValue":"aA"}"#, None),
                (r#"{"bytesValue":null}"#, None),
                // The Collector skips line breaks. The `base64` crate does not.
                (r#"{"bytesValue":"aGk/\naGk/"}"#, None),
            ],
            |value| match value.value {
                Some(any_value::Value::BytesValue(bytes)) => bytes,
                other => panic!("the value should be bytes, not {other:?}"),
            },
        );
    }

    #[test]
    fn null_gives_the_default_of_strings_messages_and_lists_only() {
        let span: Span = decode(r#"{"name":null,"attributes":null,"status":null,"events":[null]}"#).unwrap();
        assert_eq!(span.name, "");
        assert!(span.attributes.is_empty());
        assert_eq!(span.status, None);
        assert_eq!(span.events, [span::Event::default()]);

        let key_value: KeyValue = decode(r#"{"key":"k","value":null}"#).unwrap();
        assert_eq!(key_value.value, None);
        let value: AnyValue = decode(r#"{"stringValue":null}"#).unwrap();
        assert_eq!(value.value, Some(any_value::Value::StringValue(String::new())));
        let value: AnyValue = decode(r#"{"arrayValue":null}"#).unwrap();
        assert_eq!(value.value, Some(any_value::Value::ArrayValue(Default::default())));
        let value: AnyValue = decode(r#"{"kvlistValue":null}"#).unwrap();
        assert_eq!(value.value, Some(any_value::Value::KvlistValue(Default::default())));
        let metric: Metric = decode(r#"{"name":"m","gauge":null}"#).unwrap();
        assert_eq!(metric.data, Some(metric::Data::Gauge(Default::default())));

        for json in [
            r#"{"startTimeUnixNano":null}"#,
            r#"{"traceId":null}"#,
            r#"{"kind":null}"#,
            r#"{"droppedAttributesCount":null}"#,
        ] {
            assert!(decode::<Span>(json).is_err(), "{json}");
        }
        assert!(decode::<AnyValue>(r#"{"boolValue":null}"#).is_err());
        assert!(decode::<ExportMetricsServiceRequest>(
            r#"{"resourceMetrics":[{"scopeMetrics":[{"metrics":[{"histogram":{"dataPoints":[{"sum":null}]}}]}]}]}"#
        )
        .is_err());
    }

    #[test]
    fn ignores_unknown_fields() {
        let span: Span = decode(r#"{"unknown":{"nested":[1,"x",null]},"name":"op","other":1.5}"#).unwrap();
        assert_eq!(span.name, "op");

        let value: AnyValue = decode(r#"{"unknown":1,"intValue":"3","other":[]}"#).unwrap();
        assert_eq!(value.value, Some(any_value::Value::IntValue(3)));
    }

    #[test]
    fn a_oneof_takes_its_last_variant_and_fails_on_an_invalid_one() {
        check::<AnyValue, _>(
            &[
                (
                    r#"{"intValue":"1","stringValue":"x"}"#,
                    Some(Some(any_value::Value::StringValue("x".into()))),
                ),
                (
                    r#"{"stringValue":"x","int_value":"1"}"#,
                    Some(Some(any_value::Value::IntValue(1))),
                ),
                (r#"{}"#, Some(None)),
                (r#"{"intValue":1.5}"#, None),
                (r#"{"stringValue":"x","intValue":1.5}"#, None),
            ],
            |value| value.value,
        );

        let invalid_gauge = r#"{"name":"m","gauge":{"dataPoints":[{"asDouble":"x"}]}}"#;
        assert!(decode::<Metric>(invalid_gauge).is_err());
        let metric: Metric = decode(r#"{"name":"m"}"#).unwrap();
        assert_eq!(metric.data, None);
    }

    #[test]
    fn reads_one_json_value() {
        let request: ExportMetricsServiceRequest = decode(r#"{"resourceMetrics":[{}]} xyz"#).unwrap();
        assert_eq!(request.resource_metrics.len(), 1);
        let request: ExportMetricsServiceRequest = decode(r#"{}{"resourceMetrics":[{}]}"#).unwrap();
        assert_eq!(request, ExportMetricsServiceRequest::default());
        let request: ExportMetricsServiceRequest = decode("null").unwrap();
        assert_eq!(request, ExportMetricsServiceRequest::default());

        for json in ["", " ", "{", "\"x\"", "1"] {
            assert!(decode::<ExportMetricsServiceRequest>(json).is_err(), "{json:?}");
        }
    }

    #[test]
    fn differs_from_the_collector_on_purpose() {
        // The Collector takes the last of two duplicate fields. serde refuses them.
        assert!(decode::<Span>(r#"{"name":"a","name":"b"}"#).is_err());
        // The Collector refuses an array in place of a message. serde decodes it by position.
        let key_value: KeyValue = decode(r#"["k"]"#).unwrap();
        assert_eq!(key_value.key, "k");
        // The Collector takes invalid UTF-8 and lone surrogates. serde_json refuses both.
        assert!(from_json_slice::<Span>(b"{\"name\":\"\xff\"}").is_err());
        assert!(decode::<Span>(r#"{"name":"\ud800"}"#).is_err());
    }

    fn encode<T: Serialize>(value: &T) -> String {
        serde_json::to_string(value).unwrap()
    }

    #[test]
    fn encodes_export_responses_as_the_collector_does() {
        assert_eq!(
            encode(&ExportMetricsServiceResponse {
                partial_success: Some(Default::default()),
            }),
            r#"{"partialSuccess":{}}"#
        );
        assert_eq!(
            encode(&ExportLogsServiceResponse {
                partial_success: Some(Default::default()),
            }),
            r#"{"partialSuccess":{}}"#
        );
        assert_eq!(
            encode(&ExportTraceServiceResponse {
                partial_success: Some(Default::default()),
            }),
            r#"{"partialSuccess":{}}"#
        );

        assert_eq!(
            encode(&ExportMetricsServiceResponse {
                partial_success: Some(ExportMetricsPartialSuccess {
                    rejected_data_points: 3,
                    error_message: "x".into(),
                }),
            }),
            r#"{"partialSuccess":{"rejectedDataPoints":"3","errorMessage":"x"}}"#
        );
        assert_eq!(
            encode(&ExportLogsServiceResponse {
                partial_success: Some(ExportLogsPartialSuccess {
                    rejected_log_records: 3,
                    error_message: "x".into(),
                }),
            }),
            r#"{"partialSuccess":{"rejectedLogRecords":"3","errorMessage":"x"}}"#
        );
        assert_eq!(
            encode(&ExportTraceServiceResponse {
                partial_success: Some(ExportTracePartialSuccess {
                    rejected_spans: 3,
                    error_message: "x".into(),
                }),
            }),
            r#"{"partialSuccess":{"rejectedSpans":"3","errorMessage":"x"}}"#
        );
    }

    #[test]
    fn encodes_a_status_without_its_default_fields() {
        let status = Status {
            code: 3,
            message: "bad".into(),
            details: Vec::new(),
        };
        assert_eq!(encode(&status), r#"{"code":3,"message":"bad"}"#);
        assert_eq!(encode(&Status::default()), "{}");
    }

    #[test]
    fn encodes_what_it_decodes() {
        let json = format!(
            r#"{{"traceId":"{TRACE_ID}","spanId":"{SPAN_ID}","name":"op","kind":2,"startTimeUnixNano":"1","attributes":[{{"key":"k","value":{{"doubleValue":"NaN"}}}},{{"key":"b","value":{{"bytesValue":"aGk="}}}}]}}"#
        );
        let span: Span = decode(&json).unwrap();
        assert_eq!(encode(&span), json);
    }
}
