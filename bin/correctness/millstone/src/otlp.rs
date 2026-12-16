//! OTLP logs requests with resource attributes that the configuration sets.
//!
//! Some values exist only when a case runs, such as the pod UID or the container ID of the sender. A static request
//! can't hold them. The configuration gives them as references, and panoramic fills them in. Millstone then writes
//! them into the resources of the request before it sends it.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use bytes::Bytes;
use otlp_protos::opentelemetry::proto::{
    collector::logs::v1::ExportLogsServiceRequest,
    common::v1::{any_value::Value, AnyValue, KeyValue},
    logs::v1::ResourceLogs,
};
use prost::Message as _;
use saluki_error::{generic_error, GenericError};
use serde::Deserialize;

/// The log record attribute that names the fixture of a record.
const FIXTURE_ID: &str = "fixture_id";

/// An OTLP logs request, given as base64 of its protobuf encoding, and the resource attributes to set in it.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OtlpLogsPayload {
    /// The `ExportLogsServiceRequest`, encoded as protobuf and then as base64.
    pub static_base64: String,

    /// The resource attributes to set, one entry for each fixture.
    #[serde(default)]
    pub resource_attributes: Vec<ResourceAttributes>,
}

/// String resource attributes to set in the resources that hold the logs of a fixture.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceAttributes {
    /// The fixture. A resource holds the logs of the fixture when one of its log records has a `fixture_id` string
    /// attribute with this value.
    pub fixture_id: String,

    /// The attributes, by key. A value replaces every attribute of the resource with the key. If the resource has no
    /// attribute with the key, the value is added after the other attributes.
    pub set: BTreeMap<String, String>,
}

impl OtlpLogsPayload {
    /// Returns the request with the resource attributes set, encoded as protobuf.
    ///
    /// # Errors
    ///
    /// If the payload isn't valid base64, or doesn't decode as an `ExportLogsServiceRequest`, an error is returned. An
    /// error is also returned if the request holds no resources, or if an entry of `resource_attributes` names a
    /// fixture that no resource holds.
    pub fn build(&self) -> Result<Bytes, GenericError> {
        let encoded = base64::engine::general_purpose::STANDARD
            .decode(self.static_base64.trim())
            .map_err(|e| generic_error!("Invalid otlp_logs payload: `static_base64` isn't base64: {}", e))?;
        let mut request = ExportLogsServiceRequest::decode(encoded.as_slice()).map_err(|e| {
            generic_error!(
                "Invalid otlp_logs payload: `static_base64` isn't an ExportLogsServiceRequest: {}",
                e
            )
        })?;
        if request.resource_logs.is_empty() {
            return Err(generic_error!(
                "Invalid otlp_logs payload: the request holds no resources"
            ));
        }

        for entry in &self.resource_attributes {
            let mut found = false;
            for resource_logs in &mut request.resource_logs {
                if holds_fixture(resource_logs, &entry.fixture_id) {
                    found = true;
                    let attributes = &mut resource_logs.resource.get_or_insert_with(Default::default).attributes;
                    for (key, value) in &entry.set {
                        set_string(attributes, key, value);
                    }
                }
            }
            if !found {
                return Err(generic_error!(
                    "Invalid otlp_logs payload: `resource_attributes` names fixture '{}', but no log record of the \
                     request has that `fixture_id`. Fixtures in the request: {}",
                    entry.fixture_id,
                    fixture_ids(&request).into_iter().collect::<Vec<_>>().join(", ")
                ));
            }
        }

        Ok(Bytes::from(request.encode_to_vec()))
    }
}

/// Returns whether a log record of `resource_logs` belongs to the fixture `fixture_id`.
fn holds_fixture(resource_logs: &ResourceLogs, fixture_id: &str) -> bool {
    resource_logs
        .scope_logs
        .iter()
        .flat_map(|scope_logs| &scope_logs.log_records)
        .any(|record| record_fixture_id(&record.attributes) == Some(fixture_id))
}

/// Returns the fixture IDs of every log record of `request`.
fn fixture_ids(request: &ExportLogsServiceRequest) -> BTreeSet<&str> {
    request
        .resource_logs
        .iter()
        .flat_map(|resource_logs| &resource_logs.scope_logs)
        .flat_map(|scope_logs| &scope_logs.log_records)
        .filter_map(|record| record_fixture_id(&record.attributes))
        .collect()
}

fn record_fixture_id(attributes: &[KeyValue]) -> Option<&str> {
    attributes
        .iter()
        .filter(|attribute| attribute.key == FIXTURE_ID)
        .find_map(|attribute| match attribute.value.as_ref()?.value.as_ref()? {
            Value::StringValue(value) => Some(value.as_str()),
            _ => None,
        })
}

fn set_string(attributes: &mut Vec<KeyValue>, key: &str, value: &str) {
    let value = AnyValue {
        value: Some(Value::StringValue(value.to_string())),
    };
    let mut replaced = false;
    for attribute in attributes.iter_mut().filter(|attribute| attribute.key == key) {
        attribute.value = Some(value.clone());
        replaced = true;
    }
    if !replaced {
        attributes.push(KeyValue {
            key: key.to_string(),
            value: Some(value),
        });
    }
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{
        logs::v1::{LogRecord, ScopeLogs},
        resource::v1::Resource,
    };

    use super::*;

    fn string(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.to_string())),
            }),
        }
    }

    fn resource(attributes: Vec<KeyValue>, fixture_ids: &[&str]) -> ResourceLogs {
        let log_records = fixture_ids
            .iter()
            .map(|id| LogRecord {
                attributes: vec![string(FIXTURE_ID, id)],
                ..Default::default()
            })
            .collect();
        ResourceLogs {
            resource: Some(Resource {
                attributes,
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                log_records,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn payload(request: &ExportLogsServiceRequest, resource_attributes: &str) -> OtlpLogsPayload {
        let static_base64 = base64::engine::general_purpose::STANDARD.encode(request.encode_to_vec());
        serde_saphyr::from_str(&format!(
            "static_base64: \"{static_base64}\"\nresource_attributes: {resource_attributes}\n"
        ))
        .expect("payload should parse")
    }

    fn built(payload: &OtlpLogsPayload) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest::decode(payload.build().expect("payload should build")).unwrap()
    }

    fn attributes(request: &ExportLogsServiceRequest, index: usize) -> Vec<KeyValue> {
        request.resource_logs[index].resource.clone().unwrap().attributes
    }

    #[test]
    fn sets_attributes_only_in_the_resources_of_the_fixture() {
        let request = ExportLogsServiceRequest {
            resource_logs: vec![
                resource(vec![string("host.name", "host")], &["first"]),
                resource(vec![string("host.name", "host")], &["other", "second"]),
                resource(vec![string("host.name", "host")], &["untouched"]),
            ],
        };
        let payload = payload(
            &request,
            r#"[{fixture_id: first, set: {k8s.pod.uid: pod-1}}, {fixture_id: second, set: {container.id: c-1}}]"#,
        );

        let built = built(&payload);

        assert_eq!(
            attributes(&built, 0),
            [string("host.name", "host"), string("k8s.pod.uid", "pod-1")]
        );
        assert_eq!(
            attributes(&built, 1),
            [string("host.name", "host"), string("container.id", "c-1")]
        );
        assert_eq!(attributes(&built, 2), [string("host.name", "host")]);
    }

    #[test]
    fn replaces_every_attribute_with_the_key_in_place() {
        let request = ExportLogsServiceRequest {
            resource_logs: vec![resource(
                vec![
                    string("container.id", "placeholder"),
                    string("host.name", "host"),
                    string("container.id", "duplicate"),
                ],
                &["fixture"],
            )],
        };
        let payload = payload(&request, "[{fixture_id: fixture, set: {container.id: real}}]");

        assert_eq!(
            attributes(&built(&payload), 0),
            [
                string("container.id", "real"),
                string("host.name", "host"),
                string("container.id", "real"),
            ]
        );
    }

    #[test]
    fn without_resource_attributes_the_request_is_unchanged() {
        let request = ExportLogsServiceRequest {
            resource_logs: vec![resource(vec![string("host.name", "host")], &["fixture"])],
        };
        let payload = payload(&request, "[]");

        assert_eq!(built(&payload), request);
    }

    #[test]
    fn rejects_a_fixture_that_no_record_has() {
        let request = ExportLogsServiceRequest {
            resource_logs: vec![resource(vec![], &["present"])],
        };
        let payload = payload(&request, "[{fixture_id: absent, set: {container.id: c-1}}]");

        let error = payload.build().expect_err("an unknown fixture should be rejected");
        let message = error.to_string();
        assert!(message.contains("'absent'"), "{}", message);
        assert!(message.contains("present"), "{}", message);
    }

    #[test]
    fn rejects_a_payload_that_is_not_a_logs_request() {
        let not_base64 = OtlpLogsPayload {
            static_base64: "not base64!".to_string(),
            resource_attributes: Vec::new(),
        };
        assert!(not_base64.build().is_err());

        // A `resource_logs` field tag without its length.
        let truncated = OtlpLogsPayload {
            static_base64: "Cg==".to_string(),
            resource_attributes: Vec::new(),
        };
        let error = truncated.build().expect_err("a truncated request should be rejected");
        assert!(
            error.to_string().contains("isn't an ExportLogsServiceRequest"),
            "{}",
            error
        );

        let empty_request = OtlpLogsPayload {
            static_base64: String::new(),
            resource_attributes: Vec::new(),
        };
        let error = empty_request.build().expect_err("an empty request should be rejected");
        assert!(error.to_string().contains("no resources"), "{}", error);
    }
}
