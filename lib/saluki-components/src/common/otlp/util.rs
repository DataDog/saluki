//! Shared OTLP utility functions and types.
//!
//! This module contains helpers used by both the OTLP source (translator) and the Datadog trace encoder.

use std::{borrow::Cow, collections::hash_map::Entry, sync::LazyLock};

use opentelemetry_semantic_conventions::resource::*;
use otlp_protos::opentelemetry::proto::common::v1::{self as otlp_common, any_value::Value};
use saluki_common::collections::{FastHashMap, FastHashSet};
use saluki_core::data_model::event::trace::AttributeValueExt;
use saluki_core::data_model::{event::trace::AttributeValue, tags::SharedTagSet, tags::TagSet};
use stringtheory::interning::Interner;
use stringtheory::MetaString;

use crate::common::otlp::infra_attributes::ContainerTagPromotion;
use crate::common::otlp::value::otlp_value_as_string;

// ============================================================================
// Datadog attribute key constants shared across the encoder and translator
// ============================================================================

pub const KEY_DATADOG_CONTAINER_CGROUP_INODE: &str = "datadog.container.cgroup_inode";
pub const DEPLOYMENT_ENVIRONMENT_KEY: &str = "deployment.environment";

/// The kind of source that produced telemetry data.
#[derive(Debug, Clone, PartialEq)]
pub enum SourceKind {
    /// Hostname-based source.
    Hostname,
    /// AWS ECS Fargate source.
    AwsEcsFargate,
    /// AWS Lambda source.
    AwsLambda,
    /// Azure Container Apps source.
    AzureContainerApps,
    /// Azure App Service source.
    AzureAppService,
    /// Azure Functions source.
    AzureFunctions,
    /// Google Cloud Run service source.
    GcpCloudRun,
    /// Google Cloud Functions (v2) source.
    GcpCloudFunctions,
    /// Google Cloud Run job source.
    GcpCloudRunJobs,
    /// GKE Autopilot source.
    GkeAutopilot,
}

/// Represents the source of telemetry data.
#[derive(Debug, Clone)]
pub struct Source {
    /// The kind of source.
    pub kind: SourceKind,
    /// The identifier for this source.
    pub identifier: String,
}

pub(crate) const CUSTOM_CONTAINER_TAG_PREFIX: &str = "datadog.container.tag.";

static CONTAINER_MAPPINGS: LazyLock<FastHashMap<&'static str, &'static str>> = LazyLock::new(|| {
    let mut m = FastHashMap::default();
    // Containers
    m.insert(CONTAINER_ID, "container_id");
    m.insert(CONTAINER_NAME, "container_name");
    m.insert(CONTAINER_IMAGE_NAME, "image_name");
    m.insert("container.image.tag", "image_tag"); // For older semconv versions
    m.insert("container.runtime", "runtime"); // Not re-exported by semconv 0.32.1+

    // Cloud conventions
    // https://www.datadoghq.com/blog/tagging-best-practices/
    m.insert(CLOUD_PROVIDER, "cloud_provider");
    m.insert(CLOUD_REGION, "region");
    m.insert(CLOUD_AVAILABILITY_ZONE, "zone");

    // ECS conventions
    // https://github.com/DataDog/datadog-agent/blob/e081bed/pkg/tagger/collectors/ecs_extract.go
    m.insert(AWS_ECS_TASK_FAMILY, "task_family");
    m.insert(AWS_ECS_TASK_ARN, "task_arn");
    m.insert(AWS_ECS_CLUSTER_ARN, "ecs_cluster_name");
    m.insert(AWS_ECS_TASK_REVISION, "task_version");
    m.insert(AWS_ECS_CONTAINER_ARN, "ecs_container_name");

    // EKS conventions
    m.insert(AWS_EKS_CLUSTER_ARN, "eks_cluster_arn");

    // Kubernetes resource name (via semantic conventions)
    // https://github.com/DataDog/datadog-agent/blob/e081bed/pkg/util/kubernetes/const.go
    m.insert(K8S_CONTAINER_NAME, "kube_container_name");
    m.insert(K8S_CLUSTER_NAME, "kube_cluster_name");
    m.insert(K8S_DEPLOYMENT_NAME, "kube_deployment");
    m.insert(K8S_REPLICASET_NAME, "kube_replica_set");
    m.insert(K8S_STATEFULSET_NAME, "kube_stateful_set");
    m.insert(K8S_DAEMONSET_NAME, "kube_daemon_set");
    m.insert(K8S_JOB_NAME, "kube_job");
    m.insert(K8S_CRONJOB_NAME, "kube_cronjob");
    m.insert(K8S_NAMESPACE_NAME, "kube_namespace");
    m.insert(K8S_POD_NAME, "pod_name");
    m.insert(K8S_NODE_NAME, "kube_node");
    m
});

// The Datadog tag names produced by the container mappings; an attribute with one of these keys is
// already a container tag.
static CONTAINER_DD_TAG_KEYS: LazyLock<FastHashSet<&'static str>> = LazyLock::new(|| {
    let mut s = FastHashSet::with_capacity_and_hasher(CONTAINER_MAPPINGS.len(), Default::default());
    for datadog_key in CONTAINER_MAPPINGS.values() {
        s.insert(*datadog_key);
    }
    s
});

// Tag sources in increasing precedence: a Datadog-convention key, then a
// `datadog.container.tag.` prefixed attribute, then a semantic-convention mapping.
const TAG_SOURCE_DATADOG_CONVENTION: u8 = 1;
const TAG_SOURCE_CUSTOM: u8 = 2;
const TAG_SOURCE_SEMANTIC_CONVENTION: u8 = 3;

const ECS_CLUSTER_NAME_TAG: &str = "ecs_cluster_name";
const ECS_CLUSTER_ARN_TAG: &str = "cluster_arn";

// ============================================================================
// Attribute helper functions
// ============================================================================

/// Returns the value of the first attribute named `key` that holds a string.
///
/// Attributes named `key` that don't hold a string are skipped. See [`first_attribute_str`] for the `pdata` reading.
pub fn get_string_attribute<'a>(attributes: &'a [otlp_common::KeyValue], key: &str) -> Option<&'a str> {
    attributes.iter().find_map(|kv| {
        if kv.key == key {
            if let Some(Value::StringValue(s_val)) = kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(s_val.as_str())
            } else {
                None
            }
        } else {
            None
        }
    })
}

/// Extracts container tags from OTLP resource attributes and inserts them into the provided TagSet.
///
/// Tags come from semantic-convention mappings and `datadog.container.tag.` prefixed attributes,
/// ranked by the `TAG_SOURCE_*` precedences; empty values produce no tag. A later
/// semantic-convention attribute replaces an earlier one that maps to the same tag, while the first
/// custom attribute for a tag wins. A semantic-convention ECS cluster ARN gives the cluster name on
/// `ecs_cluster_name` and the ARN on `cluster_arn`.
pub fn extract_container_tags_from_resource_attributes(attributes: &[otlp_common::KeyValue], tags: &mut TagSet) {
    extract_non_consuming_container_tags(attributes, tags, false);
}

/// Extracts legacy trace container tags without promoting pre-mapped resource attributes.
pub fn extract_legacy_trace_container_tags(attributes: &[otlp_common::KeyValue], tags: &mut TagSet) {
    extract_non_consuming_container_tags(attributes, tags, true);
}

fn extract_non_consuming_container_tags(attributes: &[otlp_common::KeyValue], tags: &mut TagSet, legacy_trace: bool) {
    let mut resolved: FastHashMap<&str, (u8, &str)> = FastHashMap::default();

    for kv in attributes {
        let value = kv.value.as_ref().and_then(|v| v.value.as_ref());

        // Semantic conventions. `container.image.tags` is mapped here rather than in
        // `CONTAINER_MAPPINGS`, which traces also use: the typed trace attributes stringify arrays,
        // so traces resolve this key from the raw attributes in
        // [`resolve_otlp_trace_container_tags`] instead.
        let mapped = match CONTAINER_MAPPINGS.get(kv.key.as_str()) {
            Some(datadog_key) => non_empty_string(value).map(|s_val| (*datadog_key, s_val)),
            None if kv.key == CONTAINER_IMAGE_TAGS => first_element_or_string(value).map(|s_val| ("image_tag", s_val)),
            None if legacy_trace && kv.key == "aws.eks.cluster.arn" => {
                non_empty_string(value).map(|s_val| ("eks_cluster_arn", s_val))
            }
            None => None,
        };
        if let Some((datadog_key, s_val)) = mapped {
            // Only an ARN writes `cluster_arn`, so a later bare name replaces `ecs_cluster_name` and the earlier ARN
            // stays on `cluster_arn`. The Datadog Agent does this too, so keep it.
            let s_val = match ecs_cluster_name_from_arn(datadog_key, s_val) {
                Some(name) => {
                    insert_winning_tag(
                        &mut resolved,
                        ECS_CLUSTER_ARN_TAG,
                        TAG_SOURCE_SEMANTIC_CONVENTION,
                        s_val,
                        true,
                    );
                    name
                }
                None => s_val,
            };
            insert_winning_tag(&mut resolved, datadog_key, TAG_SOURCE_SEMANTIC_CONVENTION, s_val, true);
        }

        // Custom (datadog.container.tag namespace)
        if let Some(custom_key) = kv.key.strip_prefix(CUSTOM_CONTAINER_TAG_PREFIX) {
            if let Some(Value::StringValue(s_val)) = value {
                if !custom_key.is_empty() && !s_val.is_empty() {
                    insert_winning_tag(&mut resolved, custom_key, TAG_SOURCE_CUSTOM, s_val, false);
                }
            }
        }
    }

    for (tag_key, (_, value)) in resolved {
        tags.insert_tag(format!("{}:{}", tag_key, value));
    }
}

/// Extracts container tags from a typed attributes map and inserts them into the provided TagSet.
///
/// Tags come from three sources, ranked by the `TAG_SOURCE_*` precedences; empty values produce no
/// tag. A winning semantic-convention ECS cluster ARN gives the cluster name on `ecs_cluster_name` and
/// the ARN on `cluster_arn`.
pub fn extract_container_tags_from_attributes_map(
    attributes: &FastHashMap<MetaString, AttributeValue>, tags: &mut TagSet,
) {
    let mut resolved = resolve_container_tags_from_attributes_map(attributes);
    split_resolved_ecs_cluster_arn(&mut resolved);
    for (tag_key, (_, value)) in resolved {
        tags.insert_tag(format!("{}:{}", tag_key, value));
    }
}

/// Inserts the container tags of a trace into the provided TagSet.
///
/// A trace whose source already resolved its container tags carries them in `resolved`. Any other trace derives them
/// from its attributes.
pub fn extract_trace_container_tags(
    resolved: &[MetaString], attributes: &FastHashMap<MetaString, AttributeValue>, tags: &mut TagSet,
) {
    if resolved.is_empty() {
        extract_container_tags_from_attributes_map(attributes, tags);
        return;
    }
    for tag in resolved {
        tags.insert_tag(tag.as_ref());
    }
}

/// Resolves the container tags of an OTLP trace resource in sorted `key:value` order.
///
/// A semantic convention outranks a custom `datadog.container.tag.` attribute, which outranks a pre-mapped Datadog
/// tag. Within each rank, the first valid value wins. A valid value is a non-empty string. For a
/// `container.image.tags` array, only its first element can supply that string.
///
/// `last_semantic_wins` selects the Agent's V1 rule for semantic conventions: the last valid value wins at that rank.
///
/// The metrics and logs extractor, [`extract_container_tags_from_resource_attributes`], keeps the last semantic value.
/// The Agent function that it follows reads an unordered map, so the Agent defines no order there. The two rules are
/// meant to differ.
///
/// `enriched` lists the enrichment writes in order. Each write replaces the first occurrence of its key or appends
/// a new attribute.
pub(crate) fn resolve_otlp_trace_container_tags(
    attributes: &[otlp_common::KeyValue], enriched: &[(MetaString, MetaString)], last_semantic_wins: bool,
) -> Vec<MetaString> {
    let mut pending: FastHashMap<&str, &str> = enriched
        .iter()
        .map(|(key, value)| (key.as_ref(), value.as_ref()))
        .collect();
    let mut resolved = FastHashMap::default();

    for kv in attributes {
        let key = kv.key.as_str();
        // A write replaces the first occurrence even if the sender's value is invalid for a tag.
        let value = pending.remove(key).or_else(|| {
            let value = kv.value.as_ref().and_then(|v| v.value.as_ref());
            if key == CONTAINER_IMAGE_TAGS {
                first_element_or_string(value)
            } else {
                non_empty_string(value)
            }
        });
        if let Some(value) = value {
            resolve_trace_container_tag(&mut resolved, key, value, last_semantic_wins);
        }
    }
    // New keys follow the sender's attributes in the order that enrichment first wrote them.
    for (key, _) in enriched {
        if let Some(value) = pending.remove(key.as_ref()) {
            resolve_trace_container_tag(&mut resolved, key.as_ref(), value, last_semantic_wins);
        }
    }

    let mut tags: Vec<MetaString> = resolved
        .into_iter()
        .map(|(tag_key, (_, value))| MetaString::from(format!("{tag_key}:{value}")))
        .collect();
    tags.sort_unstable();
    tags
}

/// Records the tags from one resource attribute if its value wins.
fn resolve_trace_container_tag<'a>(
    resolved: &mut FastHashMap<&'a str, (u8, &'a str)>, key: &'a str, mut value: &'a str, last_semantic_wins: bool,
) {
    let (tag_key, source) = if let Some(datadog_key) = CONTAINER_MAPPINGS.get(key) {
        (*datadog_key, TAG_SOURCE_SEMANTIC_CONVENTION)
    } else if key == CONTAINER_IMAGE_TAGS {
        ("image_tag", TAG_SOURCE_SEMANTIC_CONVENTION)
    } else if let Some(custom_key) = key
        .strip_prefix(CUSTOM_CONTAINER_TAG_PREFIX)
        .filter(|key| !key.is_empty())
    {
        (custom_key, TAG_SOURCE_CUSTOM)
    } else if CONTAINER_DD_TAG_KEYS.contains(key) {
        (key, TAG_SOURCE_DATADOG_CONVENTION)
    } else {
        return;
    };

    if value.is_empty() {
        return;
    }
    let replace_equal = last_semantic_wins && source == TAG_SOURCE_SEMANTIC_CONVENTION;
    let wins = resolved
        .get(tag_key)
        .is_none_or(|(existing, _)| *existing < source || (replace_equal && *existing == source));
    if !wins {
        return;
    }
    if source == TAG_SOURCE_SEMANTIC_CONVENTION {
        if let Some(name) = ecs_cluster_name_from_arn(tag_key, value) {
            // In V1, a later bare name can win without replacing this ARN.
            resolved.insert(ECS_CLUSTER_ARN_TAG, (source, value));
            value = name;
        }
    }
    resolved.insert(tag_key, (source, value));
}

/// Resolves the winning source and value of every container tag in a typed attributes map.
fn resolve_container_tags_from_attributes_map(
    attributes: &FastHashMap<MetaString, AttributeValue>,
) -> FastHashMap<&str, (u8, &str)> {
    // One entry per resolved tag key: its source precedence and value.
    let mut resolved: FastHashMap<&str, (u8, &str)> = FastHashMap::default();

    for (key, value) in attributes {
        let Some(str_val) = value.as_string() else { continue };
        if str_val.is_empty() {
            continue;
        }

        // Semantic Conventions
        if let Some(datadog_key) = CONTAINER_MAPPINGS.get(key.as_ref()) {
            insert_winning_tag(
                &mut resolved,
                datadog_key,
                TAG_SOURCE_SEMANTIC_CONVENTION,
                str_val.as_ref(),
                false,
            );
        }

        // Pre-mapped Datadog-convention tag name
        if CONTAINER_DD_TAG_KEYS.contains(key.as_ref()) {
            insert_winning_tag(
                &mut resolved,
                key.as_ref(),
                TAG_SOURCE_DATADOG_CONVENTION,
                str_val.as_ref(),
                false,
            );
        }

        // Custom (datadog.container.tag namespace)
        if let Some(custom_key) = key.strip_prefix(CUSTOM_CONTAINER_TAG_PREFIX) {
            if !custom_key.is_empty() {
                insert_winning_tag(&mut resolved, custom_key, TAG_SOURCE_CUSTOM, str_val.as_ref(), false);
            }
        }
    }

    resolved
}

/// Returns a non-empty string value.
fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    match value? {
        Value::StringValue(s_val) if !s_val.is_empty() => Some(s_val),
        _ => None,
    }
}

/// Returns the cluster name when `datadog_key` is `ecs_cluster_name` and `value` is an ECS cluster ARN.
///
/// An ECS cluster ARN has the form `arn:...:cluster/<name>` with a non-empty name. The name is everything after the
/// first `:cluster/`.
fn ecs_cluster_name_from_arn<'a>(datadog_key: &str, value: &'a str) -> Option<&'a str> {
    if datadog_key != ECS_CLUSTER_NAME_TAG || !value.starts_with("arn:") {
        return None;
    }
    value
        .split_once(":cluster/")
        .map(|(_, name)| name)
        .filter(|name| !name.is_empty())
}

/// Replaces a semantic-convention ECS cluster ARN on `ecs_cluster_name` with the cluster name, and records the ARN on
/// `cluster_arn` with semantic-convention precedence.
fn split_resolved_ecs_cluster_arn<'a>(resolved: &mut FastHashMap<&'a str, (u8, &'a str)>) {
    let Some(&(TAG_SOURCE_SEMANTIC_CONVENTION, arn)) = resolved.get(ECS_CLUSTER_NAME_TAG) else {
        return;
    };
    if let Some(name) = ecs_cluster_name_from_arn(ECS_CLUSTER_NAME_TAG, arn) {
        resolved.insert(ECS_CLUSTER_NAME_TAG, (TAG_SOURCE_SEMANTIC_CONVENTION, name));
        resolved.insert(ECS_CLUSTER_ARN_TAG, (TAG_SOURCE_SEMANTIC_CONVENTION, arn));
    }
}

/// Returns the first element of an array value, or else the value itself, as a non-empty string.
fn first_element_or_string(value: Option<&Value>) -> Option<&str> {
    match value? {
        Value::ArrayValue(array) => non_empty_string(array.values.first()?.value.as_ref()),
        value => non_empty_string(Some(value)),
    }
}

/// Records a tag for `tag_key` unless a higher-precedence source already claimed it. With
/// `replace_equal`, the tag also replaces one from the same source.
fn insert_winning_tag<'a>(
    resolved: &mut FastHashMap<&'a str, (u8, &'a str)>, tag_key: &'a str, source: u8, value: &'a str,
    replace_equal: bool,
) {
    resolved
        .entry(tag_key)
        .and_modify(|existing| {
            if existing.0 < source || (replace_equal && existing.0 == source) {
                *existing = (source, value);
            }
        })
        .or_insert((source, value));
}

/// The resource attributes that [`write_infra_tag_attributes`] writes.
#[derive(Default)]
pub(crate) struct InfraTagWrites {
    /// Each write to the resource, in order.
    pub(crate) written: Vec<(MetaString, MetaString)>,
    /// The attributes to copy onto spans.
    pub(crate) span_attributes: Vec<otlp_common::KeyValue>,
}

/// Writes resolved infrastructure tags into a resource attribute map as string attributes.
///
/// Keys already recognized by container-tag extraction are written as-is; every other key follows
/// `promotion`. Writes replace existing entries with the same key, except for generated prefixed
/// copies, which never replace a value the sender provided. Valueless tags are skipped.
///
/// Returns the writes and the attributes to copy onto spans. Spans get unprefixed custom tags. With
/// `keep_container_tag_attributes`, they also get recognized and prefixed tags.
///
/// The V1 trace receive path doesn't use this function. It enriches the resource itself, with
/// [`process_tags`](super::infra_attributes::process_tags).
pub(crate) fn write_infra_tag_attributes<I: Interner>(
    tags: SharedTagSet, promotion: ContainerTagPromotion, interner: &I,
    attributes: &mut FastHashMap<MetaString, AttributeValue>, keep_container_tag_attributes: bool,
) -> InfraTagWrites {
    let mut writes = InfraTagWrites::default();

    for tag in &tags {
        let key = tag.name();
        let Some(value) = tag.value() else { continue };

        let mut write_attribute = |key| {
            let key = MetaString::from_interner(key, interner);
            let value = MetaString::from_interner(value, interner);
            attributes.insert(key.clone(), AttributeValue::String(value.clone()));
            writes.written.push((key, value));
        };

        if key.starts_with(CUSTOM_CONTAINER_TAG_PREFIX)
            || is_recognized_tag_key(key)
            || (keep_container_tag_attributes && is_known_convention_key(key))
        {
            write_attribute(key);
            if keep_container_tag_attributes {
                writes.span_attributes.push(string_key_value(key, value));
            }
            continue;
        }

        match promotion {
            ContainerTagPromotion::Off => {
                write_attribute(key);
                writes.span_attributes.push(string_key_value(key, value));
            }
            ContainerTagPromotion::Duplicate => {
                write_attribute(key);
                write_prefixed_if_absent(
                    attributes,
                    key,
                    value,
                    interner,
                    keep_container_tag_attributes,
                    &mut writes,
                );
                writes.span_attributes.push(string_key_value(key, value));
            }
            ContainerTagPromotion::Rename => {
                write_prefixed_if_absent(
                    attributes,
                    key,
                    value,
                    interner,
                    keep_container_tag_attributes,
                    &mut writes,
                );
            }
        }
    }

    writes
}

/// Sets `entries` on a resource attribute list, replacing any existing attribute with the same key.
pub fn set_resource_attributes(attributes: &mut Vec<otlp_common::KeyValue>, entries: Vec<otlp_common::KeyValue>) {
    if entries.is_empty() {
        return;
    }
    attributes.retain(|existing| entries.iter().all(|entry| entry.key != existing.key));
    attributes.extend(entries);
}

fn string_key_value(key: &str, value: &str) -> otlp_common::KeyValue {
    otlp_common::KeyValue {
        key: key.to_string(),
        value: Some(otlp_common::AnyValue {
            value: Some(Value::StringValue(value.to_string())),
        }),
    }
}

/// Writes the prefixed copy of a custom tag without replacing an entry the sender provided.
fn write_prefixed_if_absent<I: Interner>(
    attributes: &mut FastHashMap<MetaString, AttributeValue>, key: &str, value: &str, interner: &I,
    keep_container_tag_attributes: bool, writes: &mut InfraTagWrites,
) {
    let prefixed_key = format!("{CUSTOM_CONTAINER_TAG_PREFIX}{key}");
    if let Entry::Vacant(entry) = attributes.entry(MetaString::from_interner(&prefixed_key, interner)) {
        if keep_container_tag_attributes {
            writes.span_attributes.push(string_key_value(&prefixed_key, value));
        }
        let value = MetaString::from_interner(value, interner);
        writes.written.push((entry.key().clone(), value.clone()));
        entry.insert(AttributeValue::String(value));
    }
}

fn is_recognized_tag_key(key: &str) -> bool {
    CONTAINER_MAPPINGS.contains_key(key) || CONTAINER_DD_TAG_KEYS.contains(key)
}

/// Returns `true` if `key` is one of the Agent's `knownConventionKeys`: a key or a Datadog name of its
/// `ContainerMappings`.
///
/// The Agent's mappings also have `container.image.tags`, which `CONTAINER_MAPPINGS` handles separately.
pub fn is_known_convention_key(key: &str) -> bool {
    is_recognized_tag_key(key) || key == CONTAINER_IMAGE_TAGS
}

/// Returns `true` if `key` starts with the `datadog.container.tag.` prefix of custom container tags.
pub fn is_custom_container_tag_key(key: &str) -> bool {
    key.starts_with(CUSTOM_CONTAINER_TAG_PREFIX)
}

/// Returns whether `attribute` is a non-empty, string-valued Datadog-convention container tag, such as
/// `kube_namespace` or `pod_name`.
///
/// These are consumed as container tags before span conversion, so they never reach span meta. OTel convention keys
/// such as `container.id` and `k8s.namespace.name` aren't Datadog-convention keys, so they still do. An empty value
/// produces no container tag, so it stays where it is.
pub fn is_datadog_container_tag_attribute(attribute: &otlp_common::KeyValue) -> bool {
    let is_non_empty_string = matches!(
        attribute.value.as_ref().and_then(|wrapper| wrapper.value.as_ref()),
        Some(Value::StringValue(value)) if !value.is_empty()
    );
    is_non_empty_string && CONTAINER_DD_TAG_KEYS.contains(attribute.key.as_str())
}

const ATTRIBUTE_DATADOG_HOSTNAME: &str = "datadog.host.name";
const ATTRIBUTE_HOST: &str = "host";
const AZURE_RESOURCE_GROUP_NAME: &str = "azure.resourcegroup.name";
const EC2_CLUSTER_TAG_PREFIX: &str = "ec2.tag.kubernetes.io/cluster/";
const INVALID_HOSTNAMES: [&str; 6] = [
    "0.0.0.0",
    "127.0.0.1",
    "localhost",
    "localhost.localdomain",
    "localhost6.localdomain6",
    "ip6-localhost",
];

/// Returns the value of the first attribute named `key`, like `Map.Get` in `pdata`.
///
/// The inner `Option` is `None` for an attribute that is present but has an empty value.
pub(crate) fn first_attribute<'a>(attributes: &'a [otlp_common::KeyValue], key: &str) -> Option<Option<&'a Value>> {
    attributes
        .iter()
        .find(|kv| kv.key == key)
        .map(|kv| kv.value.as_ref().and_then(|v| v.value.as_ref()))
}

/// Returns the first attribute named `key` as `Map.Get` followed by `Value.Str` in `pdata` would.
///
/// Unlike [`get_string_attribute`], a present attribute that isn't a string yields `Some("")`, so a
/// presence check succeeds for it.
pub(super) fn first_attribute_str<'a>(attributes: &'a [otlp_common::KeyValue], key: &str) -> Option<&'a str> {
    first_attribute(attributes, key).map(|value| match value {
        Some(Value::StringValue(s_val)) => s_val.as_str(),
        _ => "",
    })
}

/// Sets the first attribute named `key` to a string value, or adds the attribute, like `Map.PutStr` in `pdata`.
pub(crate) fn put_str_attribute(attributes: &mut Vec<otlp_common::KeyValue>, key: &str, value: impl Into<String>) {
    let value = Some(otlp_common::AnyValue {
        value: Some(Value::StringValue(value.into())),
    });
    match attributes.iter_mut().find(|kv| kv.key == key) {
        Some(kv) => kv.value = value,
        None => attributes.push(otlp_common::KeyValue {
            key: key.to_owned(),
            value,
        }),
    }
}

/// Resolves an AKS cluster name from an Azure managed resource group name.
fn aks_cluster_name(resource_group_name: &str) -> Option<&str> {
    let segments: Vec<_> = resource_group_name.split('_').collect();
    if segments.len() < 4 || !segments[0].eq_ignore_ascii_case("mc") {
        return None;
    }

    Some(segments[segments.len() - 2])
}

/// Resolves an EKS cluster name from an EC2 Kubernetes cluster tag key.
///
/// The last matching key wins, as in the Agent's `ClusterNameFromAttributes`:
/// <https://github.com/DataDog/datadog-agent/blob/49aeaf12783b07c1016319c0197031a6311fd0dc/pkg/opentelemetry-mapping-go/otlp/attributes/ec2/ec2.go#L84-L96>
fn ec2_cluster_name(attributes: &[otlp_common::KeyValue]) -> Option<&str> {
    attributes
        .iter()
        .rev()
        .find(|attribute| attribute.key.starts_with(EC2_CLUSTER_TAG_PREFIX))
        .and_then(|attribute| attribute.key.split('/').nth(2))
}

/// Resolves the Kubernetes cluster name from resource attributes.
fn kubernetes_cluster_name(attributes: &[otlp_common::KeyValue]) -> Option<&str> {
    if let Some(cluster_name) = first_attribute_str(attributes, K8S_CLUSTER_NAME) {
        return Some(cluster_name);
    }

    match first_attribute_str(attributes, CLOUD_PROVIDER) {
        Some("azure") => first_attribute_str(attributes, AZURE_RESOURCE_GROUP_NAME).and_then(aks_cluster_name),
        Some("aws") => ec2_cluster_name(attributes),
        _ => None,
    }
}

/// Resolves the hostname for an Azure resource.
fn azure_hostname(attributes: &[otlp_common::KeyValue]) -> Option<&str> {
    first_attribute_str(attributes, HOST_ID).or_else(|| first_attribute_str(attributes, HOST_NAME))
}

/// Resolves the hostname for an EC2 resource.
fn ec2_hostname(attributes: &[otlp_common::KeyValue]) -> Option<&str> {
    first_attribute_str(attributes, HOST_ID)
}

/// Resolves the hostname for a GCP resource.
pub(super) fn gcp_hostname(attributes: &[otlp_common::KeyValue]) -> Option<String> {
    let host_name = first_attribute_str(attributes, HOST_NAME)?;
    let host_name = if host_name.matches('.').count() >= 3 {
        host_name.split_once('.').map_or(host_name, |(name, _)| name)
    } else {
        host_name
    };
    let cloud_account_id = first_attribute_str(attributes, CLOUD_ACCOUNT_ID)?;

    Some(format!("{host_name}.{cloud_account_id}"))
}

/// Resolves a Kubernetes hostname from resource attributes.
fn kubernetes_hostname(attributes: &[otlp_common::KeyValue]) -> Option<String> {
    let node_name = first_attribute_str(attributes, K8S_NODE_NAME)?;
    let cluster_name = kubernetes_cluster_name(attributes);

    Some(match cluster_name {
        Some(cluster_name) => format!("{node_name}-{cluster_name}"),
        None => node_name.to_string(),
    })
}

/// Resolves an unfiltered hostname from resource attributes.
///
/// Checks, in order: the literal `host` attribute, `datadog.host.name`, ECS Fargate (which has no
/// hostname), the cloud provider's hostname, the Kubernetes node name, `host.id`, and `host.name`.
fn unsanitized_hostname_from_attributes(attributes: &[otlp_common::KeyValue]) -> Option<Cow<'_, str>> {
    // A literal `host` of any type stops resolution, rendered as `Value.AsString` in `pdata` does. Only
    // the JSON layout of arrays and maps is approximate.
    if let Some(hostname) = first_attribute(attributes, ATTRIBUTE_HOST) {
        return Some(otlp_value_as_string(hostname));
    }

    if let Some(hostname) = first_attribute_str(attributes, ATTRIBUTE_DATADOG_HOSTNAME) {
        return Some(Cow::Borrowed(hostname));
    }

    if first_attribute_str(attributes, AWS_ECS_LAUNCHTYPE) == Some("fargate") {
        return None;
    }

    match first_attribute_str(attributes, CLOUD_PROVIDER) {
        Some("aws") => return ec2_hostname(attributes).map(Cow::Borrowed),
        Some("gcp") => return gcp_hostname(attributes).map(Cow::Owned),
        Some("azure") => return azure_hostname(attributes).map(Cow::Borrowed),
        _ => {}
    }

    kubernetes_hostname(attributes)
        .map(Cow::Owned)
        .or_else(|| first_attribute_str(attributes, HOST_ID).map(Cow::Borrowed))
        .or_else(|| first_attribute_str(attributes, HOST_NAME).map(Cow::Borrowed))
}

/// Resolves a valid hostname from resource attributes.
///
/// The hostname can be empty, for example when `datadog.host.name` isn't a string.
pub(super) fn hostname_from_attributes(attributes: &[otlp_common::KeyValue]) -> Option<Cow<'_, str>> {
    let hostname = unsanitized_hostname_from_attributes(attributes)?;
    (!INVALID_HOSTNAMES.contains(&hostname.as_ref())).then_some(hostname)
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::common::v1::{any_value::Value, AnyValue, ArrayValue, KeyValue};
    use stringtheory::interning::GenericMapInterner;

    use super::*;
    use crate::common::otlp::source::resolve_source_from_attributes;

    #[test]
    fn put_str_attribute_overwrites_the_first_attribute_or_appends() {
        let int_attribute = |key: &str, value| KeyValue {
            key: key.to_owned(),
            value: Some(AnyValue {
                value: Some(Value::IntValue(value)),
            }),
        };
        let mut attributes = vec![int_attribute("a", 1), int_attribute("a", 2)];
        put_str_attribute(&mut attributes, "a", "x");
        put_str_attribute(&mut attributes, "b", "y");
        assert_eq!(
            attributes,
            [
                string_attribute("a", "x"),
                int_attribute("a", 2),
                string_attribute("b", "y"),
            ]
        );
    }

    fn string_attribute(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(Value::StringValue(value.to_string())),
            }),
        }
    }

    #[test]
    fn map_extraction_promotes_all_three_tag_sources() {
        let mut attributes = FastHashMap::default();
        attributes.insert(
            MetaString::from("container.id"),
            AttributeValue::String(MetaString::from("abc123")),
        );
        attributes.insert(
            MetaString::from("datadog.container.tag.team"),
            AttributeValue::String(MetaString::from("checkout")),
        );
        attributes.insert(
            MetaString::from("kube_namespace"),
            AttributeValue::String(MetaString::from("payments")),
        );

        let mut tags = TagSet::default();
        extract_container_tags_from_attributes_map(&attributes, &mut tags);

        let mut got: Vec<String> = tags.into_iter().map(|tag| tag.as_str().to_string()).collect();
        got.sort();
        assert_eq!(
            got,
            vec!["container_id:abc123", "kube_namespace:payments", "team:checkout"]
        );
    }

    #[test]
    fn map_extraction_resolves_source_collisions_by_precedence() {
        let mut attributes = FastHashMap::default();
        attributes.insert(
            MetaString::from("container.id"),
            AttributeValue::String(MetaString::from("from-semconv")),
        );
        attributes.insert(
            MetaString::from("datadog.container.tag.container_id"),
            AttributeValue::String(MetaString::from("from-custom")),
        );
        attributes.insert(
            MetaString::from("kube_namespace"),
            AttributeValue::String(MetaString::from("from-convention")),
        );
        attributes.insert(
            MetaString::from("datadog.container.tag.kube_namespace"),
            AttributeValue::String(MetaString::from("from-custom")),
        );

        let mut tags = TagSet::default();
        extract_container_tags_from_attributes_map(&attributes, &mut tags);

        let mut got: Vec<String> = tags.into_iter().map(|tag| tag.as_str().to_string()).collect();
        got.sort();
        assert_eq!(got, vec!["container_id:from-semconv", "kube_namespace:from-custom"]);
    }

    #[test]
    fn map_extraction_ignores_empty_values() {
        let mut attributes = FastHashMap::default();
        attributes.insert(
            MetaString::from("datadog.container.tag.team"),
            AttributeValue::String(MetaString::from("")),
        );

        let mut tags = TagSet::default();
        extract_container_tags_from_attributes_map(&attributes, &mut tags);

        assert_eq!(tags.into_iter().count(), 0);
    }

    fn test_interner() -> GenericMapInterner {
        GenericMapInterner::new(std::num::NonZeroUsize::new(64 * 1024).expect("non-zero interner size"))
    }

    fn shared_tags(tags: &[&str]) -> SharedTagSet {
        let mut set = TagSet::default();
        for tag in tags {
            set.insert_tag(tag.to_string());
        }
        set.into_shared()
    }

    fn attr_str(attributes: &FastHashMap<MetaString, AttributeValue>, key: &str) -> Option<String> {
        attributes
            .get(key)
            .and_then(|value| value.as_string())
            .map(|value| value.as_ref().to_string())
    }

    fn written_attributes(attributes: &FastHashMap<MetaString, AttributeValue>) -> Vec<String> {
        let mut keys: Vec<String> = attributes
            .iter()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    key.as_ref(),
                    value.as_string().map(|v| v.as_ref().to_string()).unwrap_or_default()
                )
            })
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn write_infra_tag_attributes_follows_each_promotion_mode() {
        let tags = shared_tags(&["kube_namespace:payments", "team:checkout"]);

        let mut off = FastHashMap::default();
        write_infra_tag_attributes(
            tags.clone(),
            ContainerTagPromotion::Off,
            &test_interner(),
            &mut off,
            false,
        );
        assert_eq!(
            written_attributes(&off),
            vec!["kube_namespace=payments", "team=checkout"]
        );

        let mut duplicate = FastHashMap::default();
        write_infra_tag_attributes(
            tags.clone(),
            ContainerTagPromotion::Duplicate,
            &test_interner(),
            &mut duplicate,
            false,
        );
        assert_eq!(
            written_attributes(&duplicate),
            vec![
                "datadog.container.tag.team=checkout",
                "kube_namespace=payments",
                "team=checkout"
            ]
        );

        let mut rename = FastHashMap::default();
        write_infra_tag_attributes(
            tags,
            ContainerTagPromotion::Rename,
            &test_interner(),
            &mut rename,
            false,
        );
        assert_eq!(
            written_attributes(&rename),
            vec!["datadog.container.tag.team=checkout", "kube_namespace=payments"]
        );
    }

    #[test]
    fn write_infra_tag_attributes_reports_what_it_wrote() {
        const PREFIXED_TEAM: &str = "datadog.container.tag.team";
        let namespace = ("kube_namespace", "payments");
        let team = ("team", "checkout");
        let prefixed_team = (PREFIXED_TEAM, "checkout");
        let tags = shared_tags(&["kube_namespace:payments", "team:checkout", "valueless"]);
        let cases = [
            (ContainerTagPromotion::Off, false, vec![namespace, team]),
            (
                ContainerTagPromotion::Duplicate,
                false,
                vec![namespace, team, prefixed_team],
            ),
            (ContainerTagPromotion::Rename, false, vec![namespace, prefixed_team]),
            (ContainerTagPromotion::Duplicate, true, vec![namespace, team]),
            (ContainerTagPromotion::Rename, true, vec![namespace]),
        ];

        for (promotion, sender_prefixed, expected) in cases {
            let mut attributes = FastHashMap::default();
            attributes.insert("kube_namespace".into(), AttributeValue::String("sender-ns".into()));
            if sender_prefixed {
                attributes.insert(PREFIXED_TEAM.into(), AttributeValue::String("sender-team".into()));
            }
            let writes = write_infra_tag_attributes(tags.clone(), promotion, &test_interner(), &mut attributes, false);
            let written: Vec<_> = writes
                .written
                .iter()
                .map(|(key, value)| (key.as_ref(), value.as_ref()))
                .collect();
            assert_eq!(written, expected, "{promotion:?}, sender_prefixed={sender_prefixed}");
        }
    }

    #[test]
    fn write_infra_tag_attributes_returns_only_unprefixed_custom_tags_for_spans() {
        let tags = shared_tags(&["kube_namespace:payments", "team:checkout"]);
        let span_keys = |promotion| {
            write_infra_tag_attributes(
                tags.clone(),
                promotion,
                &test_interner(),
                &mut FastHashMap::default(),
                false,
            )
            .span_attributes
            .into_iter()
            .map(|kv| kv.key)
            .collect::<Vec<_>>()
        };

        assert_eq!(span_keys(ContainerTagPromotion::Off), vec!["team"]);
        assert_eq!(span_keys(ContainerTagPromotion::Duplicate), vec!["team"]);
        assert!(span_keys(ContainerTagPromotion::Rename).is_empty());
    }

    #[test]
    fn set_resource_attributes_replaces_existing_keys() {
        let kv = |key: &str, value: &str| string_key_value(key, value);
        let mut attributes = vec![kv("team", "sender"), kv("other", "kept")];

        set_resource_attributes(&mut attributes, vec![kv("team", "enriched")]);

        let pairs: Vec<_> = attributes
            .iter()
            .map(|a| match a.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(Value::StringValue(v)) => format!("{}={}", a.key, v),
                _ => a.key.clone(),
            })
            .collect();
        assert_eq!(pairs, vec!["other=kept", "team=enriched"]);
    }

    #[test]
    fn write_infra_tag_attributes_skips_tags_without_values() {
        let tags = shared_tags(&["valueless"]);

        let mut attributes = FastHashMap::default();
        write_infra_tag_attributes(
            tags,
            ContainerTagPromotion::Duplicate,
            &test_interner(),
            &mut attributes,
            false,
        );

        assert!(attributes.is_empty());
    }

    #[test]
    fn write_infra_tag_attributes_preserves_already_prefixed_keys() {
        let tags = shared_tags(&["datadog.container.tag.env:prod"]);

        let mut attributes = FastHashMap::default();
        write_infra_tag_attributes(
            tags,
            ContainerTagPromotion::Rename,
            &test_interner(),
            &mut attributes,
            false,
        );

        assert_eq!(written_attributes(&attributes), vec!["datadog.container.tag.env=prod"]);
    }

    #[test]
    fn resource_extraction_prefers_semantic_conventions_regardless_of_order() {
        let attributes = vec![
            string_attribute("datadog.container.tag.container_id", "from-custom"),
            string_attribute("container.id", "from-semconv"),
        ];

        let mut tags = TagSet::default();
        extract_container_tags_from_resource_attributes(&attributes, &mut tags);

        let mut got: Vec<String> = tags.into_iter().map(|tag| tag.as_str().to_string()).collect();
        got.sort();
        assert_eq!(got, vec!["container_id:from-semconv"]);
    }

    fn attribute(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    fn string_array(values: &[&str]) -> Value {
        Value::ArrayValue(ArrayValue {
            values: values
                .iter()
                .map(|value| AnyValue {
                    value: Some(Value::StringValue(value.to_string())),
                })
                .collect(),
        })
    }

    fn resource_container_tags(attributes: Vec<KeyValue>) -> Vec<String> {
        let mut tags = TagSet::default();
        extract_container_tags_from_resource_attributes(&attributes, &mut tags);
        let mut got: Vec<String> = tags.into_iter().map(|tag| tag.as_str().to_string()).collect();
        got.sort();
        got
    }

    #[test]
    fn resource_extraction_maps_container_image_tags() {
        let cases: Vec<(&str, Vec<KeyValue>, Vec<&str>)> = vec![
            (
                "array takes the first element",
                vec![attribute(CONTAINER_IMAGE_TAGS, string_array(&["v1", "latest"]))],
                vec!["image_tag:v1"],
            ),
            (
                "string value",
                vec![string_attribute(CONTAINER_IMAGE_TAGS, "v1")],
                vec!["image_tag:v1"],
            ),
            (
                "empty array",
                vec![attribute(CONTAINER_IMAGE_TAGS, string_array(&[]))],
                vec![],
            ),
            (
                "empty first element",
                vec![attribute(CONTAINER_IMAGE_TAGS, string_array(&["", "latest"]))],
                vec![],
            ),
            (
                "non-string first element",
                vec![attribute(
                    CONTAINER_IMAGE_TAGS,
                    Value::ArrayValue(ArrayValue {
                        values: vec![AnyValue {
                            value: Some(Value::IntValue(1)),
                        }],
                    }),
                )],
                vec![],
            ),
            (
                "only container.image.tags reads arrays",
                vec![attribute(CONTAINER_NAME, string_array(&["web"]))],
                vec![],
            ),
            (
                "later container.image.tags wins",
                vec![
                    string_attribute("container.image.tag", "old"),
                    attribute(CONTAINER_IMAGE_TAGS, string_array(&["new"])),
                ],
                vec!["image_tag:new"],
            ),
            (
                "later container.image.tag wins",
                vec![
                    attribute(CONTAINER_IMAGE_TAGS, string_array(&["new"])),
                    string_attribute("container.image.tag", "old"),
                ],
                vec!["image_tag:old"],
            ),
            (
                "empty later value doesn't replace",
                vec![
                    string_attribute("container.image.tag", "old"),
                    attribute(CONTAINER_IMAGE_TAGS, string_array(&[""])),
                ],
                vec!["image_tag:old"],
            ),
            (
                "semantic convention beats custom",
                vec![
                    attribute(CONTAINER_IMAGE_TAGS, string_array(&["v1"])),
                    string_attribute("datadog.container.tag.image_tag", "custom"),
                ],
                vec!["image_tag:v1"],
            ),
        ];

        for (name, attributes, expected) in cases {
            assert_eq!(resource_container_tags(attributes), expected, "{name}");
        }
    }

    #[test]
    fn resource_extraction_maps_aws_eks_cluster_arn() {
        const ARN: &str = "arn:aws:eks:us-east-1:123456789012:cluster/prod";
        let custom = |value: &str| string_attribute("datadog.container.tag.eks_cluster_arn", value);
        let expected = format!("eks_cluster_arn:{ARN}");

        let cases: Vec<(&str, Vec<KeyValue>, Vec<&str>)> = vec![
            (
                "full ARN is kept whole",
                vec![string_attribute(AWS_EKS_CLUSTER_ARN, ARN)],
                vec![expected.as_str()],
            ),
            ("empty string", vec![string_attribute(AWS_EKS_CLUSTER_ARN, "")], vec![]),
            (
                "non-string value",
                vec![attribute(AWS_EKS_CLUSTER_ARN, Value::IntValue(1))],
                vec![],
            ),
            (
                "semantic convention beats earlier custom",
                vec![custom("custom"), string_attribute(AWS_EKS_CLUSTER_ARN, ARN)],
                vec![expected.as_str()],
            ),
            (
                "semantic convention beats later custom",
                vec![string_attribute(AWS_EKS_CLUSTER_ARN, ARN), custom("custom")],
                vec![expected.as_str()],
            ),
            (
                "pre-mapped attribute gives no metric tag",
                vec![string_attribute("eks_cluster_arn", ARN)],
                vec![],
            ),
        ];

        for (name, attributes, expected) in cases {
            assert_eq!(resource_container_tags(attributes), expected, "{name}");
        }
    }

    #[test]
    fn known_convention_keys_include_eks_and_image_tags() {
        assert!(is_known_convention_key(AWS_EKS_CLUSTER_ARN));
        assert!(is_known_convention_key("eks_cluster_arn"));
        assert!(is_known_convention_key(CONTAINER_IMAGE_TAGS));
        assert!(!is_known_convention_key("not.a.convention.key"));
    }

    #[test]
    fn resource_extraction_keeps_last_duplicate_semantic_convention_and_first_custom() {
        let attributes = vec![
            string_attribute(CONTAINER_ID, "first"),
            string_attribute(CONTAINER_ID, "second"),
            string_attribute("datadog.container.tag.team", "first"),
            string_attribute("datadog.container.tag.team", "second"),
        ];

        assert_eq!(
            resource_container_tags(attributes),
            vec!["container_id:second", "team:first"]
        );
    }

    #[test]
    fn resource_extraction_splits_ecs_cluster_arn() {
        const ARN: &str = "arn:aws:ecs:us-east-1:123456789012:cluster/prod";
        const GOV_ARN: &str = "arn:aws-us-gov:ecs:us-gov-west-1:123456789012:cluster/prod";
        let cluster = |value: &str| string_attribute(AWS_ECS_CLUSTER_ARN, value);
        let custom_arn = || string_attribute("datadog.container.tag.cluster_arn", "custom");

        let cases: Vec<(&str, Vec<KeyValue>, Vec<String>)> = vec![
            (
                "cluster ARN",
                vec![cluster(ARN)],
                vec![format!("cluster_arn:{ARN}"), "ecs_cluster_name:prod".to_string()],
            ),
            (
                "GovCloud cluster ARN",
                vec![cluster(GOV_ARN)],
                vec![format!("cluster_arn:{GOV_ARN}"), "ecs_cluster_name:prod".to_string()],
            ),
            (
                "bare name",
                vec![cluster("prod")],
                vec!["ecs_cluster_name:prod".to_string()],
            ),
            (
                "task ARN",
                vec![cluster("arn:aws:ecs:us-east-1:123456789012:task/prod/abc")],
                vec!["ecs_cluster_name:arn:aws:ecs:us-east-1:123456789012:task/prod/abc".to_string()],
            ),
            (
                "empty cluster name",
                vec![cluster("arn:aws:ecs:us-east-1:123456789012:cluster/")],
                vec!["ecs_cluster_name:arn:aws:ecs:us-east-1:123456789012:cluster/".to_string()],
            ),
            (
                "no cluster resource",
                vec![cluster("arn:aws:ecs:cluster")],
                vec!["ecs_cluster_name:arn:aws:ecs:cluster".to_string()],
            ),
            (
                "uppercase prefix",
                vec![cluster("ARN:aws:ecs:r:a:cluster/prod")],
                vec!["ecs_cluster_name:ARN:aws:ecs:r:a:cluster/prod".to_string()],
            ),
            (
                "name after the first cluster resource",
                vec![cluster("arn:aws:ecs:r:a:cluster/a:cluster/b")],
                vec![
                    "cluster_arn:arn:aws:ecs:r:a:cluster/a:cluster/b".to_string(),
                    "ecs_cluster_name:a:cluster/b".to_string(),
                ],
            ),
            (
                "task ARN attribute is not split",
                vec![string_attribute(AWS_ECS_TASK_ARN, "arn:aws:ecs:r:a:cluster/x")],
                vec!["task_arn:arn:aws:ecs:r:a:cluster/x".to_string()],
            ),
            (
                "semantic ARN beats an earlier custom cluster_arn",
                vec![custom_arn(), cluster(ARN)],
                vec![format!("cluster_arn:{ARN}"), "ecs_cluster_name:prod".to_string()],
            ),
            (
                "semantic ARN beats a later custom cluster_arn",
                vec![cluster(ARN), custom_arn()],
                vec![format!("cluster_arn:{ARN}"), "ecs_cluster_name:prod".to_string()],
            ),
            (
                "custom cluster_arn stays with a bare name",
                vec![cluster("prod"), custom_arn()],
                vec!["cluster_arn:custom".to_string(), "ecs_cluster_name:prod".to_string()],
            ),
            (
                "custom ecs_cluster_name is not split",
                vec![string_attribute("datadog.container.tag.ecs_cluster_name", ARN)],
                vec![format!("ecs_cluster_name:{ARN}")],
            ),
            (
                "later name wins and the ARN stays",
                vec![cluster(ARN), cluster("other")],
                vec![format!("cluster_arn:{ARN}"), "ecs_cluster_name:other".to_string()],
            ),
        ];

        for (name, attributes, expected) in cases {
            assert_eq!(resource_container_tags(attributes), expected, "{name}");
        }

        assert_eq!(ecs_cluster_name_from_arn("ecs_cluster_name", ARN), Some("prod"));
        assert_eq!(ecs_cluster_name_from_arn("task_arn", ARN), None);
    }

    #[test]
    fn write_infra_tag_attributes_preserves_sender_provided_prefixed_values() {
        // The sender pinned the prefixed form, so the generated copy must not replace it.
        let mut attributes = FastHashMap::default();
        attributes.insert(
            MetaString::from("datadog.container.tag.team"),
            AttributeValue::String(MetaString::from("sender-value")),
        );

        let tags = shared_tags(&["team:tagger-value"]);
        write_infra_tag_attributes(
            tags,
            ContainerTagPromotion::Duplicate,
            &test_interner(),
            &mut attributes,
            false,
        );

        // The unprefixed form is written with replace semantics; the prefixed copy is not.
        assert_eq!(attr_str(&attributes, "team"), Some("tagger-value".to_string()));
        assert_eq!(
            attr_str(&attributes, "datadog.container.tag.team"),
            Some("sender-value".to_string())
        );
    }

    #[test]
    fn write_infra_tag_attributes_rename_preserves_sender_provided_prefixed_values() {
        let mut attributes = FastHashMap::default();
        attributes.insert(
            MetaString::from("datadog.container.tag.team"),
            AttributeValue::String(MetaString::from("sender-value")),
        );

        let tags = shared_tags(&["team:tagger-value"]);
        write_infra_tag_attributes(
            tags,
            ContainerTagPromotion::Rename,
            &test_interner(),
            &mut attributes,
            false,
        );

        assert_eq!(
            attr_str(&attributes, "datadog.container.tag.team"),
            Some("sender-value".to_string())
        );
    }

    #[test]
    fn resource_extraction_promotes_fresh_custom_tags() {
        let attributes = vec![string_attribute("datadog.container.tag.team", "checkout")];

        let mut tags = TagSet::default();
        extract_container_tags_from_resource_attributes(&attributes, &mut tags);

        let mut got: Vec<String> = tags.into_iter().map(|tag| tag.as_str().to_string()).collect();
        got.sort();
        assert_eq!(got, vec!["team:checkout"]);
    }

    #[test]
    fn resource_extraction_prefers_semantic_conventions_for_duplicate_keys() {
        let attributes = vec![
            string_attribute("container.id", "from-semconv"),
            string_attribute("datadog.container.tag.container_id", "from-custom"),
        ];

        let mut tags = TagSet::default();
        extract_container_tags_from_resource_attributes(&attributes, &mut tags);

        let mut got: Vec<String> = tags.into_iter().map(|tag| tag.as_str().to_string()).collect();
        got.sort();
        assert_eq!(got, vec!["container_id:from-semconv"]);
    }

    #[test]
    fn aks_and_ec2_cluster_name_helpers_extract_cluster_names() {
        let azure_attributes = vec![
            string_attribute(CLOUD_PROVIDER, "azure"),
            string_attribute(AZURE_RESOURCE_GROUP_NAME, "mC_resource-group_aks-cluster_region"),
        ];
        assert_eq!(kubernetes_cluster_name(&azure_attributes), Some("aks-cluster"));

        let aws_attributes = vec![
            string_attribute(CLOUD_PROVIDER, "aws"),
            string_attribute("ec2.tag.kubernetes.io/cluster/eks-cluster", "owned"),
        ];
        assert_eq!(kubernetes_cluster_name(&aws_attributes), Some("eks-cluster"));
    }

    #[test]
    fn invalid_aks_resource_group_has_no_cluster_name() {
        for resource_group_name in ["MC_too_few", "not-mc_group_cluster_region"] {
            let attributes = vec![
                string_attribute(CLOUD_PROVIDER, "azure"),
                string_attribute(AZURE_RESOURCE_GROUP_NAME, resource_group_name),
            ];
            assert_eq!(kubernetes_cluster_name(&attributes), None);
        }
    }

    fn attribute_value(key: &str, value: Value) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue { value: Some(value) }),
        }
    }

    fn empty_attribute(key: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue { value: None }),
        }
    }

    /// A named source resolution case: the attributes and the expected kind and identifier.
    type SourceCase = (&'static str, Vec<KeyValue>, Option<(SourceKind, String)>);

    fn resolved_source(attributes: Vec<KeyValue>) -> Option<(SourceKind, String)> {
        resolve_source_from_attributes(&attributes).map(|source| (source.kind, source.identifier))
    }

    fn host(identifier: &str) -> Option<(SourceKind, String)> {
        Some((SourceKind::Hostname, identifier.to_string()))
    }

    #[test]
    fn source_resolution_resolves_hostnames_in_agent_order() {
        let s = string_attribute;
        let cases: Vec<SourceCase> = vec![
            (
                "literal host beats datadog.host.name",
                vec![s(ATTRIBUTE_DATADOG_HOSTNAME, "custom"), s(ATTRIBUTE_HOST, "literal")],
                host("literal"),
            ),
            (
                "integer literal host",
                vec![
                    attribute_value(ATTRIBUTE_HOST, Value::IntValue(5)),
                    s(HOST_NAME, "name"),
                ],
                host("5"),
            ),
            (
                "boolean literal host",
                vec![attribute_value(ATTRIBUTE_HOST, Value::BoolValue(true))],
                host("true"),
            ),
            (
                "empty literal host",
                vec![empty_attribute(ATTRIBUTE_HOST), s(HOST_NAME, "name")],
                host(""),
            ),
            (
                "double literal host",
                vec![
                    attribute_value(ATTRIBUTE_HOST, Value::DoubleValue(1.5)),
                    s(HOST_NAME, "name"),
                ],
                host("1.5"),
            ),
            (
                "bytes literal host",
                vec![
                    attribute_value(ATTRIBUTE_HOST, Value::BytesValue(vec![1, 2, 3])),
                    s(HOST_NAME, "name"),
                ],
                host("AQID"),
            ),
            (
                "array literal host",
                vec![
                    attribute_value(
                        ATTRIBUTE_HOST,
                        Value::ArrayValue(ArrayValue {
                            values: vec![AnyValue {
                                value: Some(Value::StringValue("a".to_string())),
                            }],
                        }),
                    ),
                    s(HOST_NAME, "name"),
                ],
                host(r#"["a"]"#),
            ),
            (
                "invalid literal host doesn't fall through",
                vec![s(ATTRIBUTE_HOST, "localhost"), s(HOST_NAME, "name")],
                None,
            ),
            (
                "datadog.host.name beats Fargate and cloud providers",
                vec![
                    s(AWS_ECS_LAUNCHTYPE, "fargate"),
                    s(CLOUD_PROVIDER, "aws"),
                    s(HOST_ID, "i-123"),
                    s(ATTRIBUTE_DATADOG_HOSTNAME, "custom"),
                ],
                host("custom"),
            ),
            (
                "non-string datadog.host.name is an empty host",
                vec![
                    attribute_value(ATTRIBUTE_DATADOG_HOSTNAME, Value::IntValue(1)),
                    s(HOST_NAME, "name"),
                ],
                host(""),
            ),
            (
                "Fargate task",
                vec![
                    s(AWS_ECS_LAUNCHTYPE, "fargate"),
                    s(AWS_ECS_TASK_ARN, "arn"),
                    s(HOST_NAME, "name"),
                ],
                Some((SourceKind::AwsEcsFargate, "arn".to_string())),
            ),
            (
                "Fargate without a task ARN has no host",
                vec![s(AWS_ECS_LAUNCHTYPE, "fargate"), s(HOST_NAME, "name")],
                None,
            ),
            (
                "AWS uses host.id",
                vec![s(CLOUD_PROVIDER, "aws"), s(HOST_ID, "i-123"), s(HOST_NAME, "name")],
                host("i-123"),
            ),
            (
                "AWS without host.id doesn't fall back",
                vec![s(CLOUD_PROVIDER, "aws"), s(K8S_NODE_NAME, "node"), s(HOST_NAME, "name")],
                None,
            ),
            (
                "GCP shortens a qualified host.name",
                vec![
                    s(CLOUD_PROVIDER, "gcp"),
                    s(HOST_NAME, "vm.zone.c.project.internal"),
                    s(CLOUD_ACCOUNT_ID, "project"),
                ],
                host("vm.project"),
            ),
            (
                "GCP keeps a short host.name",
                vec![
                    s(CLOUD_PROVIDER, "gcp"),
                    s(HOST_NAME, "vm.zone"),
                    s(CLOUD_ACCOUNT_ID, "project"),
                ],
                host("vm.zone.project"),
            ),
            (
                "GCP needs the project",
                vec![s(CLOUD_PROVIDER, "gcp"), s(HOST_NAME, "vm")],
                None,
            ),
            (
                "Azure prefers host.id",
                vec![s(CLOUD_PROVIDER, "azure"), s(HOST_NAME, "name"), s(HOST_ID, "vm-id")],
                host("vm-id"),
            ),
            (
                "Azure falls back to host.name",
                vec![s(CLOUD_PROVIDER, "azure"), s(HOST_NAME, "name")],
                host("name"),
            ),
            (
                "Azure without host.id or host.name doesn't fall back",
                vec![s(CLOUD_PROVIDER, "azure"), s(K8S_NODE_NAME, "node")],
                None,
            ),
            (
                "Kubernetes node and cluster",
                vec![
                    s(K8S_CLUSTER_NAME, "cluster"),
                    s(K8S_NODE_NAME, "node"),
                    s(HOST_ID, "id"),
                ],
                host("node-cluster"),
            ),
            (
                "Kubernetes node with an empty cluster name",
                vec![s(K8S_NODE_NAME, "node"), s(K8S_CLUSTER_NAME, "")],
                host("node-"),
            ),
            (
                "Kubernetes node without a cluster",
                vec![s(K8S_NODE_NAME, "node"), s(HOST_NAME, "name")],
                host("node"),
            ),
            (
                "host.id beats host.name",
                vec![s(HOST_NAME, "name"), s(HOST_ID, "id")],
                host("id"),
            ),
            ("host.name", vec![s(HOST_NAME, "name")], host("name")),
            (
                "first duplicate wins even when it isn't a string",
                vec![attribute_value(HOST_NAME, Value::IntValue(1)), s(HOST_NAME, "name")],
                host(""),
            ),
            ("localhost", vec![s(HOST_NAME, "localhost")], None),
            ("0.0.0.0", vec![s(HOST_NAME, "0.0.0.0")], None),
            ("127.0.0.1", vec![s(HOST_NAME, "127.0.0.1")], None),
            (
                "localhost.localdomain",
                vec![s(HOST_NAME, "localhost.localdomain")],
                None,
            ),
            (
                "localhost6.localdomain6",
                vec![s(HOST_NAME, "localhost6.localdomain6")],
                None,
            ),
            ("ip6-localhost", vec![s(HOST_NAME, "ip6-localhost")], None),
            ("no hostname attributes", vec![s("other", "value")], None),
        ];

        for (name, attributes, expected) in cases {
            assert_eq!(resolved_source(attributes), expected, "{name}");
        }
    }

    #[test]
    fn ec2_cluster_name_uses_the_last_cluster_tag() {
        let attributes = vec![
            string_attribute("ec2.tag.kubernetes.io/cluster/first", "owned"),
            string_attribute("ec2.tag.kubernetes.io/cluster/second", "owned"),
        ];

        assert_eq!(ec2_cluster_name(&attributes), Some("second"));
    }
}
