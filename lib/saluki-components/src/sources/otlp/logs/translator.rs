use std::vec::IntoIter;

use opentelemetry_semantic_conventions::resource::SERVICE_NAME;
use otlp_protos::opentelemetry::proto::common::v1::{InstrumentationScope, KeyValue};
use otlp_protos::opentelemetry::proto::logs::v1::{LogRecord, ResourceLogs as OtlpResourceLogs, ScopeLogs};
use otlp_protos::opentelemetry::proto::resource::v1::Resource;
use saluki_common::time::get_unix_timestamp_nanos;
use saluki_core::data_model::{
    event::log::Log,
    origin::OriginTagCardinality,
    tags::{Tag, TagSet},
};
use saluki_error::GenericError;
use stringtheory::MetaString;

use crate::common::otlp::attributes::{tags_from_attributes, ResourceAttributeTagMode};
use crate::common::otlp::infra_attributes::{process_tags, ContainerTagPromotion, CustomTags};
use crate::common::otlp::origin::OtlpOriginTagResolver;
use crate::common::otlp::source::hostname_from_source_attributes;
use crate::common::otlp::util::first_attribute;
use crate::common::otlp::value::otlp_value_as_string;
use crate::common::otlp::Metrics;
use crate::sources::otlp::logs::ddtags::ddtags_tags;
use crate::sources::otlp::logs::render::OtlpLogsRenderer;
use crate::sources::otlp::logs::transform::transform_log_record;

static OTEL_SOURCE_TAG: Tag = Tag::from_static("otel_source:datadog_agent");

/// OTLP logs translation settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OtlpLogsSettings {
    /// Whether custom infra tags become the `ddtags` of each log record instead of resource attributes.
    ///
    /// Defaults to `false`.
    pub tags_as_ddtags: bool,
}

/// A translator for converting OTLP logs into DD native logs.
///
/// Translation ends with rendering each log into its content, so the logs it produces are ready for the envelope. The
/// translator keeps its render buffers between logs.
pub struct OtlpLogsTranslator {
    settings: OtlpLogsSettings,
    origin_tag_resolver: OtlpOriginTagResolver,
    renderer: OtlpLogsRenderer,
}

impl OtlpLogsTranslator {
    /// Creates a new `OtlpLogsTranslator`.
    pub fn new(settings: OtlpLogsSettings, origin_tag_resolver: OtlpOriginTagResolver) -> Self {
        Self {
            settings,
            origin_tag_resolver,
            renderer: OtlpLogsRenderer::default(),
        }
    }

    /// Translates the logs of an OTLP resource into rendered DD native logs.
    ///
    /// Every log is counted as received, including the logs that are dropped because they can't be rendered.
    pub fn translate_logs<'a>(
        &'a mut self, resource_logs: OtlpResourceLogs, metrics: &'a Metrics,
    ) -> impl Iterator<Item = Log> + 'a {
        ResourceLogsIter::new(resource_logs, &self.settings, &self.origin_tag_resolver).filter_map(|log| {
            metrics.logs_received().increment(1);
            match log {
                Ok(log) => self.renderer.render(log, metrics),
                Err(error) => {
                    self.renderer.record_failure(error, metrics);
                    None
                }
            }
        })
    }
}

/// An iterator over the logs of an OTLP resource, translated but not yet rendered.
pub(super) struct ResourceLogsIter {
    resource: Resource,
    ddtags: Option<Vec<Tag>>,
    host: Option<MetaString>,
    service: Option<MetaString>,
    attribute_tags: TagSet,
    scope_logs: IntoIter<ScopeLogs>,
    current_scope_logs: Option<(Option<InstrumentationScope>, IntoIter<LogRecord>)>,
}

impl ResourceLogsIter {
    pub(super) fn new(
        resource_logs: OtlpResourceLogs, settings: &OtlpLogsSettings, origin_tag_resolver: &OtlpOriginTagResolver,
    ) -> Self {
        let mut resource = resource_logs.resource.unwrap_or_default();
        // The Agent's logs pipeline never sets the processor's cardinality, and its default is low (`factory.go`).
        // Container tag promotion only feeds the trace agent, so logs always turn it off.
        let custom_tags = if settings.tags_as_ddtags {
            CustomTags::DdTags
        } else {
            CustomTags::Attributes(ContainerTagPromotion::Off)
        };
        let ddtags = ddtags_tags(process_tags(
            &mut resource.attributes,
            origin_tag_resolver,
            OriginTagCardinality::Low,
            custom_tags,
        ));
        // An empty host or service counts as missing, so the record fallbacks still apply.
        let host = host_from_attributes(&resource.attributes);

        let service = service_from_attributes(&resource.attributes);
        let mut attribute_tags = tags_from_attributes(&resource.attributes, ResourceAttributeTagMode::Mapped);
        attribute_tags.insert_tag(OTEL_SOURCE_TAG.clone());

        Self {
            resource,
            ddtags,
            host,
            service,
            attribute_tags,
            scope_logs: resource_logs.scope_logs.into_iter(),
            current_scope_logs: None,
        }
    }

    /// Returns the next log, or an error for a record that the Agent fails to marshal.
    fn next_log(&mut self) -> Option<Result<Log, GenericError>> {
        loop {
            let (current_scope, current_log_records) = match self.current_scope_logs.as_mut() {
                Some(current) => current,
                None => match self.scope_logs.next() {
                    Some(scope_logs) => {
                        self.current_scope_logs = Some((scope_logs.scope, scope_logs.log_records.into_iter()));
                        continue;
                    }
                    None => return None,
                },
            };

            match current_log_records.next() {
                Some(log_record) => {
                    // A host or service found on a record sticks for the rest of the resource's
                    // records, across scopes.
                    //
                    // TODO: Until a host is found, the source detectors run on every record of a resource without a
                    // host, and some of them still allocate: lowercasing `cloud.platform` for the Azure checks, and
                    // parsing `cloud.resource_id`.
                    if self.host.is_none() {
                        self.host = host_from_attributes(&log_record.attributes);
                    }
                    if self.service.is_none() {
                        self.service = service_from_attributes(&log_record.attributes);
                    }

                    let log = transform_log_record(
                        log_record,
                        &self.resource,
                        current_scope.as_ref(),
                        self.host.clone(),
                        self.service.clone(),
                        self.attribute_tags.clone(),
                        self.ddtags.as_deref(),
                    )
                    .map(|log| log.with_ingestion_timestamp(get_unix_timestamp_nanos()));

                    return Some(log);
                }
                None => {
                    self.current_scope_logs = None;
                }
            }
        }
    }
}

/// Resolves the host of a resource or record from its attributes, treating an empty hostname as
/// missing.
fn host_from_attributes(attributes: &[KeyValue]) -> Option<MetaString> {
    hostname_from_source_attributes(attributes)
        .filter(|hostname| !hostname.is_empty())
        .map(MetaString::from)
}

/// Returns the first `service.name` attribute as a string, unless it's empty.
fn service_from_attributes(attributes: &[KeyValue]) -> Option<MetaString> {
    first_attribute(attributes, SERVICE_NAME)
        .map(otlp_value_as_string)
        .filter(|service| !service.is_empty())
        .map(MetaString::from)
}

impl Iterator for ResourceLogsIter {
    type Item = Result<Log, GenericError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_log()
    }
}

#[cfg(test)]
mod tests {
    use otlp_common::any_value::Value::{DoubleValue, IntValue, KvlistValue, StringValue};
    use otlp_protos::opentelemetry::proto::common::v1::{self as otlp_common};
    use otlp_protos::opentelemetry::proto::logs::v1 as otlp_logs_v1;
    use otlp_protos::opentelemetry::proto::resource::v1 as otlp_resource_v1;
    use saluki_core::components::ComponentContext;
    use saluki_core::data_model::event::log::Log;
    use saluki_env::workload::providers::TestWorkloadProvider;
    use saluki_metrics::test::TestRecorder;
    use serde_json::Value as JsonValue;

    use super::SERVICE_NAME;
    use super::{OtlpLogsSettings, OtlpLogsTranslator, ResourceLogsIter};
    use crate::common::otlp::build_metrics;
    use crate::common::otlp::origin::OtlpOriginTagResolver;
    use crate::sources::otlp::logs::transform::DDTAGS_ATTR;

    const TRACE_ID: [u8; 16] = [
        0x08, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00,
    ];
    const SPAN_ID: [u8; 8] = [0x00, 0x00, 0x00, 0x00, 0x0a, 0x00, 0x00, 0x00];

    fn key_value_string_to_otlp_common_key_value(key: &str, value: &str) -> otlp_common::KeyValue {
        otlp_common::KeyValue {
            key: key.to_string(),
            value: Some(otlp_common::AnyValue {
                value: Some(StringValue(value.to_string())),
            }),
        }
    }

    fn string_to_any_value(val: &str) -> otlp_common::AnyValue {
        otlp_common::AnyValue {
            value: Some(StringValue(val.to_string())),
        }
    }

    fn any_value_vec_to_map(entries: Vec<(&str, otlp_common::AnyValue)>) -> otlp_common::AnyValue {
        let kvs: Vec<otlp_common::KeyValue> = entries
            .into_iter()
            .map(|(k, v)| otlp_common::KeyValue {
                key: k.to_string(),
                value: Some(v),
            })
            .collect();
        otlp_common::AnyValue {
            value: Some(KvlistValue(otlp_common::KeyValueList { values: kvs })),
        }
    }

    fn empty_resource() -> otlp_resource_v1::Resource {
        otlp_resource_v1::Resource {
            attributes: vec![],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        }
    }

    // Helper: run a single LogRecord through the translator with given resource/scope and return the Log event.
    fn translate_log(
        lr: otlp_logs_v1::LogRecord, resource: otlp_resource_v1::Resource,
        scope: Option<otlp_common::InstrumentationScope>,
    ) -> Log {
        translate_log_with_provider(lr, resource, scope, TestWorkloadProvider::new())
    }

    fn translate_log_with_provider(
        lr: otlp_logs_v1::LogRecord, resource: otlp_resource_v1::Resource,
        scope: Option<otlp_common::InstrumentationScope>, provider: TestWorkloadProvider,
    ) -> Log {
        translate_log_with_settings(lr, resource, scope, provider, OtlpLogsSettings::default())
    }

    fn translate_log_with_settings(
        lr: otlp_logs_v1::LogRecord, resource: otlp_resource_v1::Resource,
        scope: Option<otlp_common::InstrumentationScope>, provider: TestWorkloadProvider, settings: OtlpLogsSettings,
    ) -> Log {
        let scope_logs = otlp_logs_v1::ScopeLogs {
            scope,
            log_records: vec![lr],
            schema_url: String::new(),
        };
        let resource_logs = otlp_logs_v1::ResourceLogs {
            resource: Some(resource),
            scope_logs: vec![scope_logs],
            schema_url: String::new(),
        };

        let translator = ResourceLogsIter::new(
            resource_logs,
            &settings,
            &OtlpOriginTagResolver::new(std::sync::Arc::new(provider)),
        );

        let mut logs = translator
            .collect::<Result<Vec<_>, _>>()
            .expect("every record should transform");
        assert_eq!(logs.len(), 1);
        logs.remove(0)
    }

    #[test]
    fn test_transform_trace_and_span_conversion() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: Some(otlp_common::AnyValue {
                value: Some(StringValue("test message".to_string())),
            }),
            attributes: vec![key_value_string_to_otlp_common_key_value("app", "test")],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: TRACE_ID.to_vec(),
            span_id: SPAN_ID.to_vec(),
            event_name: String::new(),
        };
        let log = translate_log(lr.clone(), empty_resource(), None);

        assert_eq!(log.message(), "test message");
        assert_eq!(log.status(), "debug");
        let props = log.additional_properties();
        assert_eq!(props.get("app"), Some(&JsonValue::String("test".to_string())));
        assert_eq!(
            props.get("otel.severity_number"),
            Some(&JsonValue::String("5".to_string()))
        );
        assert_eq!(
            props.get("otel.trace_id"),
            Some(&JsonValue::String("0802030405060708000000000a000000".to_string()))
        );
        assert_eq!(
            props.get("dd.trace_id"),
            Some(&JsonValue::String("167772160".to_string()))
        );
        assert_eq!(
            props.get("otel.span_id"),
            Some(&JsonValue::String("000000000a000000".to_string()))
        );
        assert_eq!(
            props.get("dd.span_id"),
            Some(&JsonValue::String("167772160".to_string()))
        );
    }

    #[test]
    fn test_transform_resource_service() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: vec![key_value_string_to_otlp_common_key_value("app", "test")],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };

        let resource = otlp_resource_v1::Resource {
            attributes: vec![key_value_string_to_otlp_common_key_value(SERVICE_NAME, "test_service")],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        };

        let log = translate_log(lr, resource, None);
        assert_eq!(log.service(), "test_service");
        let props = log.additional_properties();
        assert_eq!(
            props.get("service.name"),
            Some(&JsonValue::String("test_service".to_string()))
        );
        assert_eq!(props.get("app"), Some(&JsonValue::String("test".into())));
    }

    #[test]
    fn test_transform_ddtags() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: vec![
                key_value_string_to_otlp_common_key_value("app", "test"),
                key_value_string_to_otlp_common_key_value(DDTAGS_ATTR, "foo:bar"),
            ],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };

        let resource = otlp_resource_v1::Resource {
            attributes: vec![key_value_string_to_otlp_common_key_value(
                SERVICE_NAME,
                "test_service_name",
            )],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        };
        let log = translate_log(lr, resource, None);
        let tags = log.tags();
        assert!(
            tags.has_tag("foo:bar")
                && tags.has_tag("service:test_service_name")
                && tags.has_tag("otel_source:datadog_agent")
        );
        assert_eq!(log.service(), "test_service_name");
    }

    #[test]
    fn k8s_node_name_maps_to_kube_node_tag() {
        let lr = otlp_logs_v1::LogRecord::default();
        let resource = otlp_resource_v1::Resource {
            attributes: vec![key_value_string_to_otlp_common_key_value("k8s.node.name", "node-1")],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        };
        let log = translate_log(lr, resource, None);
        assert!(log.tags().has_tag("kube_node:node-1"));
    }

    #[test]
    fn empty_datadog_named_resource_attribute_becomes_a_valueless_tag() {
        let lr = otlp_logs_v1::LogRecord::default();
        let resource = otlp_resource_v1::Resource {
            attributes: vec![key_value_string_to_otlp_common_key_value("env", "")],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        };
        let log = translate_log(lr, resource, None);
        assert!(log.tags().has_tag("env:"));
    }

    /// Ports the container ID detection cases of `TestInfraAttributesLogProcessor`
    /// (<https://github.com/DataDog/datadog-agent/blob/d22eedcd06ef9fcedad3d43bcab45795068b8ecc/comp/otelcol/otlp/components/processor/infraattributesprocessor/logs_test.go#L103-L161>).
    ///
    /// The detected `container.id` becomes a content property and the `container_id` tag. The container has no tags of
    /// its own, so the cases also show that detection doesn't depend on tags.
    #[test]
    fn detects_container_id_as_the_infra_attributes_processor_does() {
        use otlp_common::any_value::Value::{BoolValue, IntValue};

        let attribute = |key: &str, value| otlp_common::KeyValue {
            key: key.to_string(),
            value: Some(otlp_common::AnyValue { value: Some(value) }),
        };
        let cases = [
            ("from PID", vec![attribute("process.pid", IntValue(12345))]),
            (
                "from cgroup inode",
                vec![attribute("datadog.container.cgroup_inode", IntValue(12345))],
            ),
            (
                "from pod UID + container name",
                vec![
                    attribute(
                        "k8s.pod.uid",
                        StringValue("01234567-89ab-cdef-0123-456789abcdef".into()),
                    ),
                    attribute("k8s.container.name", StringValue("mycontainer".into())),
                    attribute("datadog.container.is_init", BoolValue(true)),
                ],
            ),
        ];

        for (name, attributes) in cases {
            let mut provider = TestWorkloadProvider::new();
            provider
                .add_process_container(12345, "test")
                .add_inode_container(12345, "test")
                .add_external_data_container("01234567-89ab-cdef-0123-456789abcdef", "mycontainer", "test");
            let resource = otlp_resource_v1::Resource {
                attributes,
                ..Default::default()
            };

            let log = translate_log_with_provider(otlp_logs_v1::LogRecord::default(), resource, None, provider);
            assert_eq!(
                log.additional_properties().get("container.id"),
                Some(&JsonValue::String("test".into())),
                "case: {name}"
            );
            assert!(log.tags().has_tag("container_id:test"), "case: {name}");
        }
    }

    #[test]
    fn keeps_an_existing_container_id() {
        let mut provider = TestWorkloadProvider::new();
        provider.add_process_container(42, "detected");
        let resource = otlp_resource_v1::Resource {
            attributes: vec![
                key_value_string_to_otlp_common_key_value("container.id", "given"),
                otlp_common::KeyValue {
                    key: "process.pid".into(),
                    value: Some(otlp_common::AnyValue {
                        value: Some(otlp_common::any_value::Value::IntValue(42)),
                    }),
                },
            ],
            ..Default::default()
        };

        let log = translate_log_with_provider(otlp_logs_v1::LogRecord::default(), resource, None, provider);
        assert_eq!(
            log.additional_properties().get("container.id"),
            Some(&JsonValue::String("given".into()))
        );
        assert!(log.tags().has_tag("container_id:given"));
        assert!(!log.tags().has_tag("container_id:detected"));
    }

    /// Infra attributes become resource attributes, so the translator places them as it places any resource
    /// attribute: known keys become tags and every key becomes a content property.
    #[test]
    fn places_infra_attributes_in_properties_and_tags() {
        let provider = TestWorkloadProvider::with_entity(
            saluki_env::workload::EntityId::Global,
            &["service:tag-service", "env:prod", "kube_namespace:ns", "team:infra"],
        );
        let log = translate_log_with_provider(otlp_logs_v1::LogRecord::default(), empty_resource(), None, provider);

        assert_eq!(log.service(), "tag-service");
        let props = log.additional_properties();
        for (key, value) in [
            ("service.name", "tag-service"),
            ("deployment.environment", "prod"),
            ("kube_namespace", "ns"),
            ("team", "infra"),
        ] {
            assert_eq!(
                props.get(key),
                Some(&JsonValue::String(value.into())),
                "property: {key}"
            );
        }
        assert!(props.get("service").is_none() && props.get("env").is_none());

        let tags = log.tags();
        for tag in ["service:tag-service", "env:prod", "kube_namespace:ns"] {
            assert!(tags.has_tag(tag), "tag: {tag}");
        }
        assert!(!tags.has_tag("team:infra"));
    }

    #[test]
    fn resource_service_name_wins_over_the_service_tag() {
        let provider =
            TestWorkloadProvider::with_entity(saluki_env::workload::EntityId::Global, &["service:tag-service"]);
        let resource = otlp_resource_v1::Resource {
            attributes: vec![key_value_string_to_otlp_common_key_value(
                SERVICE_NAME,
                "resource-service",
            )],
            ..Default::default()
        };
        let log = translate_log_with_provider(otlp_logs_v1::LogRecord::default(), resource, None, provider);

        assert_eq!(log.service(), "resource-service");
        assert!(log.tags().has_tag("service:resource-service"));
        assert!(!log.tags().has_tag("service:tag-service"));
    }

    /// Duplicate `ddtags` record attributes, which the OTLP spec forbids, lose the infra tags. The tags merge into the
    /// first attribute, but the transform reads the last one. The Agent drops them the same way:
    /// `writeDdtagsToLogRecords` updates the first attribute (`Map.Get`), and the translator keeps the last one that it
    /// visits
    /// (<https://github.com/DataDog/datadog-agent/blob/d22eedcd06ef9fcedad3d43bcab45795068b8ecc/pkg/opentelemetry-mapping-go/otlp/logs/transform.go#L133-L136>).
    #[test]
    fn duplicate_ddtags_use_the_last_record_attribute_as_the_agent_does() {
        let provider = TestWorkloadProvider::with_entity(saluki_env::workload::EntityId::Global, &["team:platform"]);
        let record = otlp_logs_v1::LogRecord {
            attributes: vec![
                key_value_string_to_otlp_common_key_value(DDTAGS_ATTR, "first:tag"),
                key_value_string_to_otlp_common_key_value(DDTAGS_ATTR, "last:tag"),
            ],
            ..Default::default()
        };
        let settings = OtlpLogsSettings { tags_as_ddtags: true };
        let log = translate_log_with_settings(record, empty_resource(), None, provider, settings);

        let tags = log.tags();
        assert!(tags.has_tag("last:tag"));
        assert!(!tags.has_tag("first:tag") && !tags.has_tag("team:platform"));
    }

    #[test]
    fn resource_host_uses_the_full_source_resolution() {
        let resource = |attributes: Vec<(&str, &str)>| otlp_resource_v1::Resource {
            attributes: attributes
                .into_iter()
                .map(|(key, value)| key_value_string_to_otlp_common_key_value(key, value))
                .collect(),
            dropped_attributes_count: 0,
            entity_refs: vec![],
        };
        let hostname = |attributes| {
            translate_log(otlp_logs_v1::LogRecord::default(), resource(attributes), None)
                .hostname()
                .to_string()
        };

        assert_eq!(
            hostname(vec![("host.name", "name"), ("datadog.host.name", "custom")]),
            "custom"
        );
        assert_eq!(
            hostname(vec![("k8s.node.name", "node"), ("k8s.cluster.name", "cluster")]),
            "node-cluster"
        );
        assert_eq!(hostname(vec![("host.name", "localhost")]), "");
        assert_eq!(
            hostname(vec![("cloud.platform", "gcp_cloud_run"), ("host.name", "name")]),
            ""
        );
    }

    #[test]
    fn empty_resource_host_falls_back_to_the_record() {
        let lr = otlp_logs_v1::LogRecord {
            attributes: vec![key_value_string_to_otlp_common_key_value("host.name", "record-host")],
            ..Default::default()
        };
        let resource = otlp_resource_v1::Resource {
            attributes: vec![otlp_common::KeyValue {
                key: "datadog.host.name".to_string(),
                value: Some(otlp_common::AnyValue {
                    value: Some(otlp_common::any_value::Value::IntValue(1)),
                }),
            }],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        };

        let log = translate_log(lr, resource, None);
        assert_eq!(log.hostname(), "record-host");
    }

    fn string_record(attributes: &[(&str, &str)]) -> otlp_logs_v1::LogRecord {
        otlp_logs_v1::LogRecord {
            attributes: attributes
                .iter()
                .map(|(key, value)| key_value_string_to_otlp_common_key_value(key, value))
                .collect(),
            ..Default::default()
        }
    }

    /// Translates one resource's scopes of records and returns each log's hostname and service.
    fn translate_hosts_and_services(
        resource_attributes: &[(&str, &str)], scopes: Vec<Vec<otlp_logs_v1::LogRecord>>,
    ) -> Vec<(String, String)> {
        let resource_logs = otlp_logs_v1::ResourceLogs {
            resource: Some(otlp_resource_v1::Resource {
                attributes: resource_attributes
                    .iter()
                    .map(|(key, value)| key_value_string_to_otlp_common_key_value(key, value))
                    .collect(),
                dropped_attributes_count: 0,
                entity_refs: vec![],
            }),
            scope_logs: scopes
                .into_iter()
                .map(|log_records| otlp_logs_v1::ScopeLogs {
                    scope: None,
                    log_records,
                    schema_url: String::new(),
                })
                .collect(),
            schema_url: String::new(),
        };

        ResourceLogsIter::new(
            resource_logs,
            &OtlpLogsSettings::default(),
            &OtlpOriginTagResolver::new(std::sync::Arc::new(
                saluki_env::workload::providers::NoopWorkloadProvider,
            )),
        )
        .map(|log| {
            let log = log.expect("every record should transform");
            (log.hostname().to_string(), log.service().to_string())
        })
        .collect()
    }

    /// A named carry-over case: resource attributes, scopes of records, and the expected hostname and
    /// service of each log.
    type CarryOverCase = (
        &'static str,
        Vec<(&'static str, &'static str)>,
        Vec<Vec<otlp_logs_v1::LogRecord>>,
        Vec<(String, String)>,
    );

    #[test]
    fn host_and_service_carry_over() {
        let pair = |host: &str, service: &str| (host.to_string(), service.to_string());
        let cases: Vec<CarryOverCase> = vec![
            (
                "resource beats record",
                vec![("host.name", "res-host"), ("service.name", "res-service")],
                vec![vec![string_record(&[
                    ("host.name", "rec-host"),
                    ("service.name", "rec-service"),
                ])]],
                vec![pair("res-host", "res-service")],
            ),
            (
                "first record's host sticks",
                vec![],
                vec![vec![string_record(&[("host.name", "first")]), string_record(&[])]],
                vec![pair("first", ""), pair("first", "")],
            ),
            (
                "first record's service sticks",
                vec![],
                vec![vec![string_record(&[("service.name", "first")]), string_record(&[])]],
                vec![pair("", "first"), pair("", "first")],
            ),
            (
                "a later record can't replace the carried values",
                vec![],
                vec![vec![
                    string_record(&[("host.name", "first"), ("service.name", "first")]),
                    string_record(&[("host.name", "second"), ("service.name", "second")]),
                ]],
                vec![pair("first", "first"), pair("first", "first")],
            ),
            (
                "reversed order only affects later records",
                vec![],
                vec![vec![
                    string_record(&[]),
                    string_record(&[("host.name", "second"), ("service.name", "second")]),
                ]],
                vec![pair("", ""), pair("second", "second")],
            ),
            (
                "carry-over crosses a scope boundary",
                vec![],
                vec![
                    vec![string_record(&[("host.name", "first"), ("service.name", "first")])],
                    vec![string_record(&[])],
                ],
                vec![pair("first", "first"), pair("first", "first")],
            ),
            (
                "record fallback uses the full hostname resolution",
                vec![],
                vec![vec![string_record(&[
                    ("host.name", "name"),
                    ("datadog.host.name", "custom"),
                ])]],
                vec![pair("custom", "")],
            ),
            (
                "an invalid record host doesn't stick",
                vec![],
                vec![vec![
                    string_record(&[("host.name", "localhost")]),
                    string_record(&[("host.name", "second")]),
                ]],
                vec![pair("", ""), pair("second", "")],
            ),
            (
                "a serverless record has no host",
                vec![],
                vec![vec![string_record(&[
                    ("cloud.platform", "gcp_cloud_run"),
                    ("host.name", "name"),
                ])]],
                vec![pair("", "")],
            ),
            (
                "an empty resource service falls back to the record",
                vec![("service.name", "")],
                vec![vec![string_record(&[("service.name", "rec-service")])]],
                vec![pair("", "rec-service")],
            ),
        ];

        for (name, resource, scopes, expected) in cases {
            assert_eq!(translate_hosts_and_services(&resource, scopes), expected, "{name}");
        }
    }

    #[test]
    fn test_transform_service_from_log_attribute() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: vec![
                key_value_string_to_otlp_common_key_value("app", "test"),
                key_value_string_to_otlp_common_key_value(SERVICE_NAME, "test_service_name"),
            ],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        assert_eq!(log.service(), "test_service_name");
        let props = log.additional_properties();
        assert_eq!(
            props.get("service.name"),
            Some(&JsonValue::String("test_service_name".to_string()))
        );
    }

    #[test]
    fn test_transform_trace_from_attributes() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: vec![
                key_value_string_to_otlp_common_key_value("spanid", "2e26da881214cd7c"),
                key_value_string_to_otlp_common_key_value("traceid", "437ab4d83468c540bb0f3398a39faa59"),
            ],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        let props = log.additional_properties();
        assert_eq!(
            props.get("otel.trace_id"),
            Some(&JsonValue::String("437ab4d83468c540bb0f3398a39faa59".to_string()))
        );
        assert_eq!(
            props.get("otel.span_id"),
            Some(&JsonValue::String("2e26da881214cd7c".to_string()))
        );
        assert_eq!(props.get("dd.span_id"), Some(&JsonValue::from("3325585652813450620")));
        assert_eq!(props.get("dd.trace_id"), Some(&JsonValue::from("13479048940416379481")));
    }

    #[test]
    fn test_transform_invalid_trace() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: vec![
                key_value_string_to_otlp_common_key_value("app", "test"),
                key_value_string_to_otlp_common_key_value("spanid", "2e26da881214cd7c"),
                key_value_string_to_otlp_common_key_value("traceid", "invalidtraceid"),
                key_value_string_to_otlp_common_key_value(SERVICE_NAME, "otlp_col"),
            ],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        let props = log.additional_properties();
        assert!(props.get("otel.trace_id").is_none());
        assert!(props.get("dd.trace_id").is_none());
        assert_eq!(
            props.get("otel.span_id"),
            Some(&JsonValue::String("2e26da881214cd7c".to_string()))
        );
        assert_eq!(props.get("dd.span_id"), Some(&JsonValue::from("3325585652813450620")));
    }

    #[test]
    fn test_transform_trace_from_attributes_size_error() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: vec![
                key_value_string_to_otlp_common_key_value("app", "test"),
                key_value_string_to_otlp_common_key_value("spanid", "2023675201651514964"),
                key_value_string_to_otlp_common_key_value(
                    "traceid",
                    "eb068afe5e53704f3b0dc3d3e1e397cb760549a7b58547db4f1dee845d9101f8db1ccf8fdd0976a9112f",
                ),
                key_value_string_to_otlp_common_key_value(SERVICE_NAME, "otlp_col"),
            ],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        let props = log.additional_properties();
        assert!(props.get("otel.trace_id").is_none());
        assert!(props.get("dd.trace_id").is_none());
        assert!(props.get("otel.span_id").is_none());
        assert!(props.get("dd.span_id").is_none());
    }

    #[test]
    fn test_derive_status_precedence() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: "alert".to_string(),
            body: None,
            attributes: vec![key_value_string_to_otlp_common_key_value("app", "test")],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: vec![0; 16],
            span_id: vec![0; 8],
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        assert_eq!(log.status(), "alert");
        let props = log.additional_properties();
        assert_eq!(
            props.get("otel.severity_text"),
            Some(&JsonValue::String("alert".to_string()))
        );
        assert_eq!(
            props.get("otel.severity_number"),
            Some(&JsonValue::String("5".to_string()))
        );
    }

    #[test]
    fn test_translated_logs_get_an_ingestion_timestamp() {
        let before = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let log = translate_log(otlp_logs_v1::LogRecord::default(), empty_resource(), None);
        let after = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;

        let ingestion_timestamp = log
            .ingestion_timestamp()
            .expect("translated logs should have an ingestion time");
        assert!((before..=after).contains(&ingestion_timestamp));
    }

    #[test]
    fn test_transform_body_message_comes_from_body() {
        let body = string_to_any_value("This is log");
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 13,
            severity_text: String::new(),
            body: Some(body),
            attributes: Vec::new(),
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        assert_eq!(log.message(), "This is log");
        assert_eq!(log.status(), "warn");
        let props = log.additional_properties();
        assert_eq!(
            props.get("otel.severity_number"),
            Some(&JsonValue::String("13".to_string()))
        );
    }

    #[test]
    fn test_log_level_attribute_sets_status() {
        let body = string_to_any_value("This is log");
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 0,
            severity_text: String::new(),
            body: Some(body),
            attributes: vec![
                key_value_string_to_otlp_common_key_value("app", "test"),
                key_value_string_to_otlp_common_key_value("level", "error"),
            ],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        assert_eq!(log.message(), "This is log");
        assert_eq!(log.status(), "error");
    }

    #[test]
    fn test_resource_attributes_in_additional_properties() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: vec![key_value_string_to_otlp_common_key_value("app", "test")],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let resource = otlp_resource_v1::Resource {
            attributes: vec![
                key_value_string_to_otlp_common_key_value(SERVICE_NAME, "test_service_name"),
                key_value_string_to_otlp_common_key_value("key", "val"),
            ],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        };
        let log = translate_log(lr, resource, None);
        let props = log.additional_properties();
        assert_eq!(props.get("key"), Some(&JsonValue::String("val".to_string())));
        assert_eq!(
            props.get("service.name"),
            Some(&JsonValue::String("test_service_name".to_string()))
        );
        assert_eq!(props.get("app"), Some(&JsonValue::String("test".into())))
    }

    #[test]
    fn test_dd_hostname_and_service_preserved() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: Vec::new(),
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let resource = otlp_resource_v1::Resource {
            attributes: vec![
                key_value_string_to_otlp_common_key_value("hostname", "example_host"),
                key_value_string_to_otlp_common_key_value("service", "test_service"),
            ],
            dropped_attributes_count: 0,
            entity_refs: vec![],
        };
        let log = translate_log(lr, resource, None);
        let props = log.additional_properties();
        assert_eq!(
            props.get("otel.service"),
            Some(&JsonValue::String("test_service".to_string()))
        );
        assert_eq!(
            props.get("otel.hostname"),
            Some(&JsonValue::String("example_host".to_string()))
        );
    }

    #[test]
    fn test_nestings() {
        let nested = any_value_vec_to_map(vec![
            (
                "nest1",
                any_value_vec_to_map(vec![("nest2", string_to_any_value("val"))]),
            ),
            (
                "nest3",
                any_value_vec_to_map(vec![(
                    "nest4",
                    any_value_vec_to_map(vec![("nest5", string_to_any_value("val2"))]),
                )]),
            ),
            ("nest6", string_to_any_value("val3")),
        ]);

        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 0,
            severity_text: String::new(),
            body: None,
            attributes: vec![otlp_common::KeyValue {
                key: "root".to_string(),
                value: Some(nested),
            }],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        let props = log.additional_properties();
        assert_eq!(
            props.get("root.nest1.nest2"),
            Some(&JsonValue::String("val".to_string()))
        );
        assert_eq!(
            props.get("root.nest3.nest4.nest5"),
            Some(&JsonValue::String("val2".to_string()))
        );
        assert_eq!(props.get("root.nest6"), Some(&JsonValue::String("val3".to_string())));
        // Severity number 0 has no name, so a log with no other status has none.
        assert_eq!(log.status(), "");
    }

    #[test]
    fn test_too_many_nestings() {
        // Nested map deeper than MAX_DEPTH(10)
        let deep = any_value_vec_to_map(vec![(
            "nest2",
            any_value_vec_to_map(vec![(
                "nest3",
                any_value_vec_to_map(vec![(
                    "nest4",
                    any_value_vec_to_map(vec![(
                        "nest5",
                        any_value_vec_to_map(vec![
                            (
                                "nest6",
                                any_value_vec_to_map(vec![(
                                    "nest7",
                                    any_value_vec_to_map(vec![(
                                        "nest8",
                                        any_value_vec_to_map(vec![(
                                            "nest9",
                                            any_value_vec_to_map(vec![(
                                                "nest10",
                                                any_value_vec_to_map(vec![(
                                                    "nest11",
                                                    any_value_vec_to_map(vec![("nest12", string_to_any_value("ok"))]),
                                                )]),
                                            )]),
                                        )]),
                                    )]),
                                )]),
                            ),
                            (
                                "nest14",
                                any_value_vec_to_map(vec![("nest15", string_to_any_value("ok2"))]),
                            ),
                        ]),
                    )]),
                )]),
            )]),
        )]);
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 0,
            severity_text: String::new(),
            body: None,
            attributes: vec![otlp_common::KeyValue {
                key: "nest1".to_string(),
                value: Some(deep),
            }],
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        let props = log.additional_properties();
        assert_eq!(
            props.get("nest1.nest2.nest3.nest4.nest5.nest6.nest7.nest8.nest9.nest10"),
            Some(&JsonValue::String("{\"nest11\":{\"nest12\":\"ok\"}}".to_string()))
        );
        assert_eq!(
            props.get("nest1.nest2.nest3.nest4.nest5.nest14.nest15"),
            Some(&JsonValue::String("ok2".to_string()))
        );
    }

    #[test]
    fn test_timestamps_formatted_properly() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 1_700_499_303_397_000_000u64,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: None,
            attributes: Vec::new(),
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let log = translate_log(lr, empty_resource(), None);
        let props = log.additional_properties();
        assert_eq!(
            props.get("otel.timestamp"),
            Some(&JsonValue::String("1700499303397000000".to_string()))
        );
        assert_eq!(
            props.get("@timestamp"),
            Some(&JsonValue::String("2023-11-20T16:55:03.397Z".to_string()))
        );
    }

    #[test]
    fn test_scope_attributes_included() {
        let lr = otlp_logs_v1::LogRecord {
            time_unix_nano: 0,
            observed_time_unix_nano: 0,
            severity_number: 5,
            severity_text: String::new(),
            body: Some(string_to_any_value("hello world")),
            attributes: Vec::new(),
            dropped_attributes_count: 0,
            flags: 0,
            trace_id: Vec::new(),
            span_id: Vec::new(),
            event_name: String::new(),
        };
        let mut scope = otlp_common::InstrumentationScope::default();
        scope.attributes.push(key_value_string_to_otlp_common_key_value(
            "otelcol.component.id",
            "otlp",
        ));
        scope.attributes.push(key_value_string_to_otlp_common_key_value(
            "otelcol.component.kind",
            "Receiver",
        ));
        let log = translate_log(lr, empty_resource(), Some(scope));
        assert_eq!(log.message(), "hello world");
        let props = log.additional_properties();
        assert_eq!(
            props.get("otelcol.component.id"),
            Some(&JsonValue::String("otlp".to_string()))
        );
        assert_eq!(
            props.get("otelcol.component.kind"),
            Some(&JsonValue::String("Receiver".to_string()))
        );
    }

    #[test]
    fn translate_logs_renders_and_counts_each_log() {
        let recorder = TestRecorder::default();
        let _recorder_guard = metrics::set_default_local_recorder(&recorder);
        let metrics = build_metrics(&ComponentContext::test_source("otlp_test"));

        let resource_logs = otlp_logs_v1::ResourceLogs {
            scope_logs: vec![otlp_logs_v1::ScopeLogs {
                log_records: vec![
                    otlp_logs_v1::LogRecord {
                        body: Some(string_to_any_value("first")),
                        ..Default::default()
                    },
                    // The Agent fails to marshal a NaN record attribute, so this log is dropped.
                    otlp_logs_v1::LogRecord {
                        attributes: vec![otlp_common::KeyValue {
                            key: "ratio".to_string(),
                            value: Some(otlp_common::AnyValue {
                                value: Some(DoubleValue(f64::NAN)),
                            }),
                        }],
                        ..Default::default()
                    },
                    otlp_logs_v1::LogRecord {
                        body: Some(string_to_any_value("second")),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut translator = OtlpLogsTranslator::new(
            OtlpLogsSettings::default(),
            OtlpOriginTagResolver::new(std::sync::Arc::new(
                saluki_env::workload::providers::NoopWorkloadProvider,
            )),
        );

        let contents = translator
            .translate_logs(resource_logs, &metrics)
            .map(|log| {
                assert!(log.additional_properties().is_empty());
                log.message().to_string()
            })
            .collect::<Vec<_>>();
        assert_eq!(
            contents,
            [
                r#"{"message":"first","status":""}"#,
                r#"{"message":"second","status":""}"#
            ]
        );

        let tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("message_type", "otlp_logs"),
        ];
        assert_eq!(recorder.counter(("component_events_received_total", tags)), Some(3));
        let dropped_tags: &[(&str, &str)] = &[
            ("component_id", "otlp_test"),
            ("component_type", "source"),
            ("drop_reason", "render_failure"),
            ("intentional", "false"),
            ("message_type", "otlp_logs"),
        ];
        assert_eq!(
            recorder.counter(("component_events_dropped_total", dropped_tags)),
            Some(1)
        );
    }

    #[test]
    fn service_name_renders_as_a_string() {
        let int = |value| otlp_common::AnyValue {
            value: Some(IntValue(value)),
        };
        let attribute = |key: &str, value| otlp_common::KeyValue {
            key: key.to_string(),
            value: Some(value),
        };
        let resource = |attributes| otlp_resource_v1::Resource {
            attributes,
            ..Default::default()
        };
        let record = |attributes| otlp_logs_v1::LogRecord {
            attributes,
            ..Default::default()
        };

        // (case, resource, record, service)
        let cases = [
            (
                "a non-string resource service",
                resource(vec![attribute(SERVICE_NAME, int(12))]),
                record(vec![]),
                "12",
            ),
            (
                "a non-string record service",
                resource(vec![]),
                record(vec![attribute(SERVICE_NAME, int(7))]),
                "7",
            ),
            (
                "only the first resource service counts, and an empty one falls back to the record",
                resource(vec![
                    attribute(SERVICE_NAME, string_to_any_value("")),
                    attribute(SERVICE_NAME, string_to_any_value("second")),
                ]),
                record(vec![attribute(SERVICE_NAME, string_to_any_value("record"))]),
                "record",
            ),
        ];

        for (name, resource, record, service) in cases {
            let log = translate_log(record, resource, None);
            assert_eq!(log.service(), service, "{}", name);
        }
    }
}
