use prost::Message;

use super::decode_utf8_lossy;
use crate::opentelemetry::proto::{
    collector::logs::v1::ExportLogsServiceRequest,
    common::v1::{any_value::Value, AnyValue, ArrayValue, EntityRef, InstrumentationScope, KeyValue, KeyValueList},
    logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
    resource::v1::Resource,
};

/// Encodes a length-delimited field.
fn field(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = vec![(tag << 3) | 2];
    prost::encoding::encode_varint(value.len() as u64, &mut out);
    out.extend_from_slice(value);
    out
}

/// Encodes a request with one log record, whose body is the encoded `AnyValue`.
fn request_with_body(any_value: &[u8]) -> Vec<u8> {
    field(1, &field(2, &field(2, &field(5, any_value))))
}

fn decode(wire: &[u8]) -> Result<ExportLogsServiceRequest, prost::DecodeError> {
    decode_utf8_lossy(wire)
}

fn body(request: &ExportLogsServiceRequest) -> Option<&Value> {
    request.resource_logs[0].scope_logs[0].log_records[0]
        .body
        .as_ref()
        .and_then(|body| body.value.as_ref())
}

fn string_value(text: &str) -> AnyValue {
    AnyValue {
        value: Some(Value::StringValue(text.into())),
    }
}

#[test]
fn replaces_invalid_utf8_as_from_utf8_lossy_does() {
    for input in [
        &b"hello"[..],
        b"\xff",
        b"\x80",
        b"caf\xe9",
        b"\xe0\xa0",
        b"\xff\xfe",
        b"\xf0\x9f\x98",
        b"\xed\xa0\x80",
        "already \u{fffd}".as_bytes(),
    ] {
        let wire = request_with_body(&field(1, input));
        let decoded = decode(&wire).unwrap();
        let expected = String::from_utf8_lossy(input).into_owned();
        assert_eq!(body(&decoded), Some(&Value::StringValue(expected)), "input: {input:x?}");

        let valid = String::from_utf8(input.to_vec()).is_ok();
        assert_eq!(ExportLogsServiceRequest::decode(wire.as_slice()).is_ok(), valid);
    }
}

#[test]
fn decodes_valid_requests_as_decode_does() {
    let wire = full_request("valid \u{e9} text").encode_to_vec();
    assert_eq!(
        decode(&wire).unwrap(),
        ExportLogsServiceRequest::decode(wire.as_slice()).unwrap()
    );
}

#[test]
fn repairs_nested_strings_and_keeps_bytes() {
    let invalid = b"\xe0\xa0";
    let array = field(1, &field(1, invalid));
    let decoded = decode(&request_with_body(&field(5, &array))).unwrap();
    assert_eq!(
        body(&decoded),
        Some(&Value::ArrayValue(ArrayValue {
            values: vec![string_value("\u{fffd}")],
        }))
    );

    let decoded = decode(&request_with_body(&field(7, invalid))).unwrap();
    assert_eq!(body(&decoded), Some(&Value::BytesValue(invalid.to_vec())));
}

#[test]
fn rejects_malformed_protobuf() {
    for malformed in [&b"\x00"[..], b"\x0a\x7f", b"\x0a\x80", b"\x0e"] {
        assert!(decode(malformed).is_err(), "input: {malformed:x?}");

        let mut wire = request_with_body(&field(1, b"\xe0\xa0"));
        wire.extend_from_slice(malformed);
        assert!(decode(&wire).is_err(), "input after invalid UTF-8: {malformed:x?}");
    }
}

#[test]
fn keeps_the_recursion_limit() {
    let mut value = field(1, b"\xe0\xa0");
    for _ in 0..110 {
        // An `AnyValue` that holds an `ArrayValue` that holds the previous `AnyValue`.
        value = field(5, &field(1, &value));
    }
    assert!(decode(&request_with_body(&value)).is_err());
}

#[test]
fn merges_repeated_fields_as_decode_does() {
    // The last value of a field wins, even when an earlier one held invalid UTF-8.
    let mut wire = field(1, b"\xe0\xa0");
    wire.extend(field(1, b"last"));
    let decoded = decode(&request_with_body(&wire)).unwrap();
    assert_eq!(body(&decoded), Some(&Value::StringValue("last".into())));

    // A later member of a oneof replaces an earlier one.
    let mut wire = field(1, b"\xe0\xa0");
    wire.extend(field(7, b"\xe0\xa0"));
    let decoded = decode(&request_with_body(&wire)).unwrap();
    assert_eq!(body(&decoded), Some(&Value::BytesValue(b"\xe0\xa0".to_vec())));
}

/// Builds a request that holds `text` in each string field that a log request has.
fn full_request(text: &str) -> ExportLogsServiceRequest {
    let attributes = || {
        vec![KeyValue {
            key: text.into(),
            value: Some(string_value(text)),
        }]
    };
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: attributes(),
                entity_refs: vec![EntityRef {
                    schema_url: text.into(),
                    r#type: text.into(),
                    id_keys: vec![text.into()],
                    description_keys: vec![text.into()],
                }],
                ..Default::default()
            }),
            schema_url: text.into(),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: text.into(),
                    version: text.into(),
                    attributes: attributes(),
                    ..Default::default()
                }),
                schema_url: text.into(),
                log_records: vec![LogRecord {
                    severity_text: text.into(),
                    event_name: text.into(),
                    attributes: attributes(),
                    trace_id: b"\xe0\xa0".to_vec(),
                    span_id: b"\xff\xfe".to_vec(),
                    body: Some(AnyValue {
                        value: Some(Value::ArrayValue(ArrayValue {
                            values: vec![
                                string_value(text),
                                AnyValue {
                                    value: Some(Value::KvlistValue(KeyValueList { values: attributes() })),
                                },
                                AnyValue {
                                    value: Some(Value::BytesValue(b"\xe0\xa0".to_vec())),
                                },
                            ],
                        })),
                    }),
                    ..Default::default()
                }],
            }],
        }],
    }
}

#[test]
fn repairs_every_string_field_of_a_log_request() {
    // Encode a placeholder in each string field, then turn each placeholder into invalid UTF-8 of the same length.
    let mut wire = full_request("repairXY").encode_to_vec();
    let mut replaced = 0;
    for i in 0..wire.len() - 1 {
        if wire[i..i + 2] == *b"XY" {
            wire[i..i + 2].copy_from_slice(b"\xe0\xa0");
            replaced += 1;
        }
    }
    assert_eq!(replaced, 19);

    assert!(ExportLogsServiceRequest::decode(wire.as_slice()).is_err());
    assert_eq!(decode(&wire).unwrap(), full_request("repair\u{fffd}"));
}
