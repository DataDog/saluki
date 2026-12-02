//! Container ID detection for OTLP resources.
//!
//! [`inject_container_id`] adds `container.id` to resource attributes that have none, as `ProcessTags` does in the
//! Datadog Agent's infra attributes processor
//! (<https://github.com/DataDog/datadog-agent/blob/d22eedcd06ef9fcedad3d43bcab45795068b8ecc/comp/otelcol/otlp/components/processor/infraattributesprocessor/common.go#L99-L104>).
//! It reads the origin information from the attributes as `originInfoFromAttributes` does, and asks the workload
//! provider for the container with
//! [`get_container_id_for_origin`][saluki_env::WorkloadProvider::get_container_id_for_origin]. The container doesn't
//! need tags.
//!
//! The process ID comes from the sender, so it can belong to another PID namespace or another host. The Agent uses it
//! the same way.

use std::borrow::Cow;

use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, KeyValue};
use saluki_core::data_model::origin::{RawExternalData, RawLocalData, RawOrigin};

use super::origin::OtlpOriginTagResolver;
use super::util::{first_attribute, put_str_attribute};
use super::value::otlp_value_as_string;

const CONTAINER_ID: &str = "container.id";
const PROCESS_PID: &str = "process.pid";
const K8S_POD_UID: &str = "k8s.pod.uid";
const K8S_CONTAINER_NAME: &str = "k8s.container.name";
const CGROUP_INODE: &str = "datadog.container.cgroup_inode";

/// Adds `container.id` to OTLP resource attributes, if the key is absent and the workload provider finds the container.
///
/// A `container.id` of any type, including an empty value, counts as present.
pub fn inject_container_id(attributes: &mut Vec<KeyValue>, resolver: &OtlpOriginTagResolver) {
    if first_attribute(attributes, CONTAINER_ID).is_some() {
        return;
    }
    let origin_attributes = OriginAttributes::from_attributes(attributes);
    let Some(container_id) = resolver.container_id_for_origin(&origin_attributes.raw_origin()) else {
        return;
    };
    put_str_attribute(attributes, CONTAINER_ID, container_id.as_ref());
}

/// The origin information of an OTLP resource, as `originInfoFromAttributes` reads it
/// (<https://github.com/DataDog/datadog-agent/blob/d22eedcd06ef9fcedad3d43bcab45795068b8ecc/comp/otelcol/otlp/components/processor/infraattributesprocessor/common.go#L208-L237>).
///
/// The Agent also reads `datadog.container.is_init`, but its External Data lookup ignores the init flag, as the
/// workload provider does.
#[derive(Debug, Default, PartialEq)]
struct OriginAttributes<'a> {
    process_id: u32,
    cgroup_inode: u64,
    pod_uid: Cow<'a, str>,
    container_name: Cow<'a, str>,
}

impl<'a> OriginAttributes<'a> {
    /// Reads the origin information from OTLP resource attributes.
    ///
    /// The process ID and the cgroup inode count only as integers, with two's-complement truncation, as Go's
    /// `uint32(...)` and `uint64(...)` do. The pod UID and the container name accept any type, and convert to a string
    /// as `pdata`'s `AsString` does. Only the first attribute with a key counts, as with `Map.Get`.
    fn from_attributes(attributes: &'a [KeyValue]) -> Self {
        // A valueless attribute fills its slot with `None`, so a later attribute with the same key doesn't count.
        let mut process_id = None;
        let mut cgroup_inode = None;
        let mut pod_uid = None;
        let mut container_name = None;
        for attribute in attributes {
            let slot = match attribute.key.as_str() {
                PROCESS_PID => &mut process_id,
                CGROUP_INODE => &mut cgroup_inode,
                K8S_POD_UID => &mut pod_uid,
                K8S_CONTAINER_NAME => &mut container_name,
                _ => continue,
            };
            if slot.is_none() {
                *slot = Some(attribute.value.as_ref().and_then(|value| value.value.as_ref()));
            }
        }

        let mut origin = Self::default();
        if let Some(Some(Value::IntValue(process_id))) = process_id {
            origin.process_id = *process_id as u32;
        }
        if let Some(Some(Value::IntValue(inode))) = cgroup_inode {
            origin.cgroup_inode = *inode as u64;
        }
        if let Some(value) = pod_uid {
            origin.pod_uid = otlp_value_as_string(value);
        }
        if let Some(value) = container_name {
            origin.container_name = otlp_value_as_string(value);
        }
        origin
    }

    /// Returns the raw origin to look the container up with.
    ///
    /// A zero process ID or inode is absent. External Data needs both the pod UID and the container name.
    fn raw_origin(&self) -> RawOrigin<'_> {
        let mut origin = RawOrigin::default();
        origin.set_process_id(self.process_id);
        if self.cgroup_inode != 0 {
            let mut local_data = RawLocalData::default();
            local_data.set_inode(self.cgroup_inode);
            origin.set_raw_local_data(local_data);
        }
        if !self.pod_uid.is_empty() && !self.container_name.is_empty() {
            origin.set_raw_external_data(RawExternalData::new(&self.pod_uid, &self.container_name));
        }
        origin
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use otlp_protos::opentelemetry::proto::common::v1::{AnyValue, ArrayValue, KeyValueList};
    use saluki_env::workload::providers::TestWorkloadProvider;

    use super::*;

    fn attribute(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    fn valueless(key: &str) -> KeyValue {
        KeyValue {
            key: key.to_owned(),
            value: None,
        }
    }

    fn string(value: &str) -> Value {
        Value::StringValue(value.to_owned())
    }

    /// A provider where each source of origin information identifies a different container, none with tags.
    fn resolver() -> OtlpOriginTagResolver {
        let mut provider = TestWorkloadProvider::new();
        provider
            .add_process_container(42, "pid-container")
            .add_process_container(u32::MAX, "max-pid-container")
            .add_inode_container(4242, "inode-container")
            .add_inode_container(u64::MAX, "max-inode-container")
            .add_external_data_container("pod-uid", "app", "app-container")
            .add_external_data_container("123", "456", "int-container")
            .add_external_data_container("true", "false", "bool-container")
            .add_external_data_container("1.5", "app", "double-container")
            .add_external_data_container("AQI=", "app", "bytes-container")
            .add_external_data_container(r#"["pod"]"#, "app", "array-container")
            .add_external_data_container(r#"{"pod":"uid"}"#, "app", "map-container");
        OtlpOriginTagResolver::new(Arc::new(provider))
    }

    #[test]
    fn injection_matrix() {
        use Value::{BoolValue, BytesValue, DoubleValue, IntValue};

        let pid = |value| attribute(PROCESS_PID, value);
        let inode = |value| attribute(CGROUP_INODE, value);
        let pod_uid = |value| attribute(K8S_POD_UID, value);
        let container_name = |value| attribute(K8S_CONTAINER_NAME, value);
        let external_data = || vec![pod_uid(string("pod-uid")), container_name(string("app"))];

        // `None` means that the attributes don't change, and `Some` gives the injected `container.id`.
        let cases: Vec<(&str, Vec<KeyValue>, Option<&str>)> = vec![
            // `container.id` counts as present with any type, even when it's empty.
            ("missing container.id", vec![pid(IntValue(42))], Some("pid-container")),
            (
                "empty container.id",
                vec![attribute(CONTAINER_ID, string("")), pid(IntValue(42))],
                None,
            ),
            (
                "integer container.id",
                vec![attribute(CONTAINER_ID, IntValue(7)), pid(IntValue(42))],
                None,
            ),
            (
                "valueless container.id",
                vec![valueless(CONTAINER_ID), pid(IntValue(42))],
                None,
            ),
            ("nothing to detect from", vec![], None),
            // The process ID counts only as an integer, truncated as Go's `uint32(...)` does.
            ("negative PID", vec![pid(IntValue(-1))], Some("max-pid-container")),
            (
                "overflowing PID",
                vec![pid(IntValue((1 << 32) + 42))],
                Some("pid-container"),
            ),
            ("PID that truncates to zero", vec![pid(IntValue(1 << 32))], None),
            ("zero PID", vec![pid(IntValue(0))], None),
            ("string PID", vec![pid(string("42"))], None),
            ("double PID", vec![pid(DoubleValue(42.0))], None),
            // The cgroup inode counts only as an integer, converted as Go's `uint64(...)` does.
            ("negative inode", vec![inode(IntValue(-1))], Some("max-inode-container")),
            ("zero inode", vec![inode(IntValue(0))], None),
            ("string inode", vec![inode(string("4242"))], None),
            // External Data needs both the pod UID and the container name, which convert as `AsString` does.
            ("pod UID only", vec![pod_uid(string("pod-uid"))], None),
            ("container name only", vec![container_name(string("app"))], None),
            (
                "empty pod UID",
                vec![pod_uid(string("")), container_name(string("app"))],
                None,
            ),
            ("pod UID and container name", external_data(), Some("app-container")),
            (
                "integer pod UID and container name",
                vec![pod_uid(IntValue(123)), container_name(IntValue(456))],
                Some("int-container"),
            ),
            (
                "boolean pod UID and container name",
                vec![pod_uid(BoolValue(true)), container_name(BoolValue(false))],
                Some("bool-container"),
            ),
            (
                "double pod UID",
                vec![pod_uid(DoubleValue(1.5)), container_name(string("app"))],
                Some("double-container"),
            ),
            (
                "bytes pod UID",
                vec![pod_uid(BytesValue(vec![1, 2])), container_name(string("app"))],
                Some("bytes-container"),
            ),
            (
                "array pod UID",
                vec![
                    pod_uid(Value::ArrayValue(ArrayValue {
                        values: vec![AnyValue {
                            value: Some(string("pod")),
                        }],
                    })),
                    container_name(string("app")),
                ],
                Some("array-container"),
            ),
            (
                "map pod UID",
                vec![
                    pod_uid(Value::KvlistValue(KeyValueList {
                        values: vec![attribute("pod", string("uid"))],
                    })),
                    container_name(string("app")),
                ],
                Some("map-container"),
            ),
            // The provider tries the process ID, then the cgroup inode, then External Data.
            (
                "all sources",
                [vec![pid(IntValue(42)), inode(IntValue(4242))], external_data()].concat(),
                Some("pid-container"),
            ),
            (
                "unknown PID before inode",
                [vec![pid(IntValue(7)), inode(IntValue(4242))], external_data()].concat(),
                Some("inode-container"),
            ),
            (
                "unknown PID and inode before External Data",
                [vec![pid(IntValue(7)), inode(IntValue(7))], external_data()].concat(),
                Some("app-container"),
            ),
            // Only the first attribute with a key counts, as in `pdata`'s `Map.Get`.
            (
                "string PID before integer PID",
                vec![pid(string("42")), pid(IntValue(42))],
                None,
            ),
            (
                "valueless PID before integer PID",
                vec![valueless(PROCESS_PID), pid(IntValue(42))],
                None,
            ),
        ];

        let resolver = resolver();
        for (name, attributes, expected) in cases {
            let mut injected = attributes.clone();
            inject_container_id(&mut injected, &resolver);

            let outcome = if injected == attributes {
                None
            } else {
                assert_eq!(injected.len(), attributes.len() + 1, "case: {name}");
                assert_eq!(injected[..attributes.len()], attributes[..], "case: {name}");
                match injected.last() {
                    Some(KeyValue {
                        key,
                        value:
                            Some(AnyValue {
                                value: Some(Value::StringValue(value)),
                            }),
                    }) if key == CONTAINER_ID => Some(value.as_str()),
                    other => panic!("case {name}: unexpected attribute {other:?}"),
                }
            };
            assert_eq!(outcome, expected, "case: {name}");
        }
    }

    #[test]
    fn raw_origin_leaves_zero_and_incomplete_values_unset() {
        let attributes = [
            attribute(PROCESS_PID, Value::IntValue(0)),
            attribute(CGROUP_INODE, Value::IntValue(0)),
            attribute(K8S_POD_UID, string("pod-uid")),
        ];
        let origin_attributes = OriginAttributes::from_attributes(&attributes);
        let origin = origin_attributes.raw_origin();

        assert_eq!(origin.process_id(), None);
        assert!(origin.local_data().is_empty());
        assert!(origin.external_data().is_none());
    }
}
