//! The label fixtures: OTLP metrics whose names and tags both receivers must produce in the same way.
//!
//! Each probe isolates one rule that renames a metric, copies it, or turns an attribute into a tag. A probe is a gauge,
//! or a metric of another type where the rule needs one, with one point. A probe whose name starts with
//! `otlpprobe.mlabel.` has the name `otlpprobe.mlabel.<area>.<id>`, and no probe name is a prefix of another. The area
//! `map` holds the probes on which both receivers agree, in every profile. The area `gap` holds the probes on which
//! the receivers differ.
//!
//! Every output below has the tags `host:correctness-testing`, `instrumentation_scope:n/a` and
//! `instrumentation_scope_version:n/a`, unless the description of the probe says otherwise. A resource without a scope
//! has the two `n/a` tags. A value is 1, unless the description says otherwise.

use otlp_protos::opentelemetry::proto::{
    common::v1::{InstrumentationScope, KeyValue},
    metrics::v1::{AggregationTemporality, HistogramDataPoint, Metric, ResourceMetrics, ScopeMetrics},
    resource::v1::Resource,
};

use super::{
    delta_histogram, gauge, histogram, host_gauge, host_name, monotonic_sum, non_monotonic_sum, point, point_time,
    request, resource, resource_metrics, stats_payload_envelope, NOV_2023_NANOS, ONE_SECOND_NANOS, STATS_PAYLOAD_NAME,
};
use crate::common::{array, boolean, bytes, double, empty, int, kv, map, string, EKS_CLUSTER_ARN};

/// The name of a probe of the area `area`.
fn name(area: &str, id: &str) -> String {
    format!("otlpprobe.mlabel.{}.{}", area, id)
}

/// A resource with `attributes` that holds the gauge `name` of value 1, whose point has `point_attributes`.
fn probe(name: &str, attributes: Vec<KeyValue>, point_attributes: Vec<KeyValue>) -> ResourceMetrics {
    resource_metrics(
        resource(attributes),
        None,
        vec![gauge(name, vec![point(point_time(1), 1.0, point_attributes)])],
    )
}

/// A delta histogram of one point, with the bounds 1 and 10, the buckets 1, 2 and 3, count 6, and sum 23.5. The point
/// has `attributes`.
fn attributed_histogram(name: &str, attributes: Vec<KeyValue>) -> Metric {
    histogram(
        name,
        AggregationTemporality::Delta,
        vec![HistogramDataPoint {
            attributes,
            start_time_unix_nano: NOV_2023_NANOS,
            time_unix_nano: NOV_2023_NANOS + 10 * ONE_SECOND_NANOS,
            count: 6,
            sum: Some(23.5),
            bucket_counts: vec![1, 2, 3],
            explicit_bounds: vec![1.0, 10.0],
            ..Default::default()
        }],
    )
}

/// A delta monotonic sum with the one point `value`, at `NOV_2023_NANOS`, whose data point has `attributes`.
fn delta_sum(name: &str, value: f64, attributes: Vec<KeyValue>) -> Metric {
    monotonic_sum(
        name,
        AggregationTemporality::Delta,
        vec![point(NOV_2023_NANOS, value, attributes)],
    )
}

/// A key and an empty value, which has no case of the `oneof`.
fn unset_value(key: &str) -> KeyValue {
    kv(key, empty())
}

/// A key with no value message at all.
fn absent_value(key: &str) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: None,
    }
}

/// Kafka metric names that historically triggered remapping, tag copying, filter fan-out, and collision renaming, and
/// the names that a receiver renames or copies when it remaps runtime metrics.
///
/// Both receivers leave every name as it is, and add no copy. Each metric is a gauge of one point, in a resource without
/// attributes, unless the description says otherwise.
///
/// - `kafka.producer.request-rate` and `kafka.producer.byte-rate`, with the tag `client-id:producer-1`, and the values
///   1 and 1.
/// - `kafka.network.io` with `state:out`, `state:in` and `state:unknown` (1, 2 and 3), `kafka.request.time.avg` with
///   `type:produce`, `type:fetchconsumer` and `type:fetchfollower` (1, 2 and 3), `kafka.purgatory.size` with
///   `type:unexpected`, and `kafka.consumer_group.offset` with `group:analytics`: 8 series.
/// - Six more producer names that a remapping receiver renames with the prefix `otel.`, because their renamed copy
///   would collide with a Datadog name: `response-rate`, `request-latency-avg`, `compression-rate`,
///   `record-retry-rate`, `record-send-rate` and `record-error-rate`, with `client-id:producer-1`, and the consumer name
///   `kafka.consumer.fetch-size-avg`, with `client-id:consumer-1`. Together with `kafka.producer.request-rate`, these
///   are the 8 names of the list. `kafka.producer.byte-rate` is not one of them.
/// - `process.cpu.time`, a delta monotonic sum of 12, and `process.memory.usage`, of 11. A remapping receiver renames
///   these two with the prefix `otel.`. Both receivers compare them, because the comparison keeps the prefix `process.`.
/// - `system.cpu.utilization` of 0.25, with `state:idle`. The comparison leaves out the prefix `system.`, so only the
///   steps on the intakes see it. A remapping receiver renames it with `otel.`, which the count under `otel.` and the
///   steps on the intakes find. Such a receiver also copies it as `system.cpu.idle`, which the case does not find: the
///   CPU check of the Agent sends `system.cpu.idle` to both intakes.
/// - `jvm.gc.collections.count`, a delta monotonic sum of 4 with `name:G1 Young Generation` and of 8 with
///   `name:G1 Old Generation`, and `jvm.gc.collections.elapsed`, of 16 and 32 with the same tags. A remapping receiver
///   copies them as `jvm.gc.minor_collection_count` and its relatives, with the name of the collector as a tag.
/// - `process.runtime.go.goroutines` of 41, `jvm.thread.count` of 42 and `process.runtime.jvm.threads.count` of 43. A
///   receiver that maps runtime metrics copies them as `runtime.go.num_goroutine` and `jvm.thread_count`.
/// - `otel.otlpprobe.mlabel.decoy` and `runtime.otlpprobe.mlabel.decoy`. They are the only metrics under the prefixes
///   `otel.` and `runtime.`, so a count of the points under each prefix finds a rename or a copy.
///
/// So each intake holds 17 points under `kafka.`, 5 under `jvm.`, 4 under `process.`, and 1 under each of `otel.` and
/// `runtime.`. After the filter of the comparison, each side holds 28 series.
pub fn kafka_parity_fixture() -> Vec<u8> {
    let tagged = |key: &str, values: &[&str]| {
        values
            .iter()
            .zip(1..)
            .map(|(value, n)| point(NOV_2023_NANOS, f64::from(n), vec![kv(key, string(value))]))
            .collect::<Vec<_>>()
    };
    let collector = |value: f64, collector: &str| point(NOV_2023_NANOS, value, vec![kv("name", string(collector))]);
    let counted = |name: &str, young: f64, old: f64| {
        monotonic_sum(
            name,
            AggregationTemporality::Delta,
            vec![
                collector(young, "G1 Young Generation"),
                collector(old, "G1 Old Generation"),
            ],
        )
    };
    let unit_gauge = |name: &str, value: f64| gauge(name, vec![point(NOV_2023_NANOS, value, vec![])]);

    let mut metrics = vec![
        gauge("kafka.producer.request-rate", tagged("client-id", &["producer-1"])),
        gauge("kafka.producer.byte-rate", tagged("client-id", &["producer-1"])),
        gauge("kafka.network.io", tagged("state", &["out", "in", "unknown"])),
        gauge(
            "kafka.request.time.avg",
            tagged("type", &["produce", "fetchconsumer", "fetchfollower"]),
        ),
        gauge("kafka.purgatory.size", tagged("type", &["unexpected"])),
        gauge("kafka.consumer_group.offset", tagged("group", &["analytics"])),
    ];
    metrics.extend(
        [
            "response-rate",
            "request-latency-avg",
            "compression-rate",
            "record-retry-rate",
            "record-send-rate",
            "record-error-rate",
        ]
        .iter()
        .map(|rate| {
            gauge(
                &format!("kafka.producer.{}", rate),
                tagged("client-id", &["producer-1"]),
            )
        }),
    );
    metrics.push(gauge(
        "kafka.consumer.fetch-size-avg",
        tagged("client-id", &["consumer-1"]),
    ));
    metrics.extend([
        delta_sum("process.cpu.time", 12.0, vec![]),
        unit_gauge("process.memory.usage", 11.0),
        gauge(
            "system.cpu.utilization",
            vec![point(NOV_2023_NANOS, 0.25, vec![kv("state", string("idle"))])],
        ),
        counted("jvm.gc.collections.count", 4.0, 8.0),
        counted("jvm.gc.collections.elapsed", 16.0, 32.0),
        unit_gauge("process.runtime.go.goroutines", 41.0),
        unit_gauge("jvm.thread.count", 42.0),
        unit_gauge("process.runtime.jvm.threads.count", 43.0),
        unit_gauge("otel.otlpprobe.mlabel.decoy", 1.0),
        unit_gauge("runtime.otlpprobe.mlabel.decoy", 1.0),
    ]);
    request(vec![resource_metrics(None, None, metrics)])
}

/// The probes of the resource attributes that both profiles hold: a `resource_attributes_as_tags` of `false` and of
/// `true`. Each one is a gauge in a resource of its own, with the area `map`.
///
/// With `false`, a receiver adds the tags of its recognized mappings and no other resource attribute. With `true`, it
/// adds the same tags and a tag for every attribute of the resource, under the key of the attribute. So a probe has the
/// tags below with `false`, and the tags below and its raw attributes with `true`. A tag that a raw attribute repeats
/// is listed once.
///
/// - `core`, with `service.name`, `service.version`, `service.namespace`, `service.instance.id`,
///   `deployment.environment.name` and `deployment.environment`: `service:otlp-test`, `version:1.2.3`,
///   `service.namespace:shop`, `service.instance.id:instance-42`, `env:production` and `env:legacy`. The two forms of the
///   environment give two tags.
/// - `k8s_labels`, with the three `tags.datadoghq.com/` labels `env`, `service` and `version` and the six
///   `app.kubernetes.io/` labels `name`, `instance`, `version`, `component`, `part-of` and `managed-by`: `env:prod`,
///   `service:checkout`, `version:2.0.0`, `kube_app_name:web`, `kube_app_instance:web-1`, `kube_app_version:3.1`,
///   `kube_app_component:frontend`, `kube_app_part_of:shop` and `kube_app_managed_by:helm`.
/// - `dd_named`, with the attributes `kube_namespace`, `git.commit.sha` and `cluster_name`, which are the names of
///   Datadog tags: the same three tags with the same values, `kube_namespace:shop-ns`, `git.commit.sha:0123abc` and
///   `cluster_name:prod-cluster`.
/// - `dd_empty`, with `env` of the empty string and `kube_namespace` of the integer 5, which are the names of Datadog
///   tags: `env:` and `kube_namespace:`, tags with no value. A receiver does not check the value of an attribute with
///   the name of a Datadog tag. With `true`, the raw attributes also give `env:n/a` and `kube_namespace:5`.
/// - `container`, with the container, Kubernetes, cloud and ECS attributes below: `container_id:0123456789abcdef`,
///   `container_name:web`, `image_name:nginx`, `runtime:containerd`, `kube_namespace:shop-ns`, `pod_name:web-0`,
///   `kube_deployment:web`, `region:us-east-1`, `zone:us-east-1a`, `task_family:web-family` and `task_version:7`. The
///   resource has no `k8s.node.name`, `k8s.cluster.name` or `cloud.provider`, which take part in the choice of the host.
/// - `custom_container`, with `datadog.container.tag.team`, a custom container tag, and `datadog.container.tag.
///   container_id` with the value `custom-id`, next to `container.id` with the value `real-id`: `team:platform` and
///   `container_id:real-id`. The semantic convention wins over the custom tag with the same name.
/// - `process`, with `process.executable.name`, `process.executable.path`, `process.pid` and `process.owner`: only
///   `process.executable.name:otelcol` with `false`. The path, the process ID and the owner are tags with `true` only.
/// - `os`, with `os.type`: `os.type:linux`.
/// - `empty_os_type`, with `os.type` of the empty string: no tag with `false`, and `os.type:n/a` with `true`.
/// - `dp_vs_resource`, with the data point attribute `env` of `dp` and the resource attribute `deployment.environment`
///   of `res`: `env:dp` and `env:res`. The tags of a data point and of the resource of the same key do not replace one
///   another. With `true`, the resource also gives `deployment.environment:res`.
/// - `shadow`, with the attribute `shadow.key` of `datapoint` on the data point and of `resource` on the resource:
///   `shadow.key:datapoint` with `false`, which does not read the resource attribute, and `shadow.key:resource` with
///   `true`. A resource attribute replaces the data point attribute of its key.
/// - `unmapped`, with `custom.resource.attribute` of `present`: no tag with `false`, and
///   `custom.resource.attribute:present` with `true`.
/// - `dp_types`, a resource without attributes, whose data point has the attributes `code` of the integer 200, `ok` of
///   the boolean true, `ratio` of the double 0.5, and `status` of the empty string: `code:200`, `ok:true`, `ratio:0.5`
///   and `status:n/a`. The tag of a data point attribute with an empty value has the value `n/a`.
fn mapping_probes() -> Vec<ResourceMetrics> {
    let mapped = |id: &str, resource_attributes: Vec<KeyValue>, point_attributes: Vec<KeyValue>| {
        probe(&name("map", id), resource_attributes, point_attributes)
    };
    let text = |key: &str, value: &str| kv(key, string(value));

    vec![
        mapped(
            "core",
            vec![
                text("service.name", "otlp-test"),
                text("service.version", "1.2.3"),
                text("service.namespace", "shop"),
                text("service.instance.id", "instance-42"),
                text("deployment.environment.name", "production"),
                text("deployment.environment", "legacy"),
            ],
            vec![],
        ),
        mapped(
            "k8s_labels",
            vec![
                text("tags.datadoghq.com/env", "prod"),
                text("tags.datadoghq.com/service", "checkout"),
                text("tags.datadoghq.com/version", "2.0.0"),
                text("app.kubernetes.io/name", "web"),
                text("app.kubernetes.io/instance", "web-1"),
                text("app.kubernetes.io/version", "3.1"),
                text("app.kubernetes.io/component", "frontend"),
                text("app.kubernetes.io/part-of", "shop"),
                text("app.kubernetes.io/managed-by", "helm"),
            ],
            vec![],
        ),
        mapped(
            "dd_named",
            vec![
                text("kube_namespace", "shop-ns"),
                text("git.commit.sha", "0123abc"),
                text("cluster_name", "prod-cluster"),
            ],
            vec![],
        ),
        mapped("dd_empty", vec![text("env", ""), kv("kube_namespace", int(5))], vec![]),
        mapped(
            "container",
            vec![
                text("container.id", "0123456789abcdef"),
                text("container.name", "web"),
                text("container.image.name", "nginx"),
                text("container.runtime", "containerd"),
                text("k8s.namespace.name", "shop-ns"),
                text("k8s.pod.name", "web-0"),
                text("k8s.deployment.name", "web"),
                text("cloud.region", "us-east-1"),
                text("cloud.availability_zone", "us-east-1a"),
                text("aws.ecs.task.family", "web-family"),
                text("aws.ecs.task.revision", "7"),
            ],
            vec![],
        ),
        mapped(
            "custom_container",
            vec![
                text("datadog.container.tag.team", "platform"),
                text("datadog.container.tag.container_id", "custom-id"),
                text("container.id", "real-id"),
            ],
            vec![],
        ),
        mapped(
            "process",
            vec![
                text("process.executable.name", "otelcol"),
                text("process.executable.path", "/usr/bin/otelcol"),
                // A number that no process has, because a receiver looks up the container of a process ID.
                kv("process.pid", int(4_242_424)),
                text("process.owner", "root"),
            ],
            vec![],
        ),
        mapped("os", vec![text("os.type", "linux")], vec![]),
        mapped("empty_os_type", vec![text("os.type", "")], vec![]),
        mapped(
            "dp_vs_resource",
            vec![text("deployment.environment", "res")],
            vec![text("env", "dp")],
        ),
        mapped(
            "shadow",
            vec![text("shadow.key", "resource")],
            vec![text("shadow.key", "datapoint")],
        ),
        mapped("unmapped", vec![text("custom.resource.attribute", "present")], vec![]),
        mapped(
            "dp_types",
            vec![],
            vec![
                kv("code", int(200)),
                kv("ok", boolean(true)),
                kv("ratio", double(0.5)),
                text("status", ""),
            ],
        ),
    ]
}

/// The probe `map.image_tags`, which the default profile holds: a resource whose `container.image.tags` is the array
/// `v1.2.3` and `latest`. The first element gives the tag `image_tag:v1.2.3`.
fn image_tags_probe() -> ResourceMetrics {
    probe(
        &name("map", "image_tags"),
        vec![kv(
            "container.image.tags",
            array(vec![string("v1.2.3"), string("latest")]),
        )],
        vec![],
    )
}

/// The probe `map.eks`, which the default profile holds: a resource whose `aws.eks.cluster.arn` is
/// `arn:aws:eks:us-east-1:123456789012:cluster/prod`. Both receivers add
/// `eks_cluster_arn:arn:aws:eks:us-east-1:123456789012:cluster/prod`.
fn eks_probe() -> ResourceMetrics {
    probe(
        &name("map", "eks"),
        vec![kv("aws.eks.cluster.arn", string(EKS_CLUSTER_ARN))],
        vec![],
    )
}

/// The probe `map.ecs_cluster`, which the default profile holds: a resource whose `aws.ecs.cluster.arn` is the cluster
/// ARN `arn:aws:ecs:us-east-1:123456789012:cluster/prod`. Both receivers give the cluster name on
/// `ecs_cluster_name:prod` and the ARN on `cluster_arn:arn:aws:ecs:us-east-1:123456789012:cluster/prod`.
fn ecs_cluster_probe() -> ResourceMetrics {
    probe(
        &name("map", "ecs_cluster"),
        vec![kv(
            "aws.ecs.cluster.arn",
            string("arn:aws:ecs:us-east-1:123456789012:cluster/prod"),
        )],
        vec![],
    )
}

/// The probes `map.device_series` and `map.device_sketch`, which the default profile holds: a gauge and a delta
/// histogram whose data point has the attribute `device` of `eth0`. Both receivers move the tag `device:eth0` of the
/// gauge to a `device` resource of its series. The comparison does not read that resource, so the series has no
/// `device` tag. Both receivers send the sketch with the tag `device:eth0`, because they move a `device` tag for series
/// only.
fn device_probes() -> Vec<ResourceMetrics> {
    vec![
        probe(
            &name("map", "device_series"),
            vec![],
            vec![kv("device", string("eth0"))],
        ),
        resource_metrics(
            None,
            None,
            vec![attributed_histogram(
                &name("map", "device_sketch"),
                vec![kv("device", string("eth0"))],
            )],
        ),
    ]
}

/// One request for `core_resource_attributes_fixture`: the mapping probes, `image_tags`, `eks`, `ecs_cluster` and the
/// device probes.
pub fn core_resource_attributes_fixture() -> Vec<u8> {
    let mut resources = mapping_probes();
    resources.push(image_tags_probe());
    resources.push(eks_probe());
    resources.push(ecs_cluster_probe());
    resources.extend(device_probes());
    request(resources)
}

/// The probes of the area `map` that only the profile with `resource_attributes_as_tags` of `true` holds. Each is a
/// delta monotonic sum of 5, in a resource with a `datadog.metric.as_type` attribute. Both receivers read the
/// attribute of the resource as one of the data point, and send the series below.
///
/// - `astype_resource`, in a resource whose `datadog.metric.as_type` is `rate`: a rate of 5, with
///   `datadog.metric.as_type:rate`.
/// - `astype_precedence`, in a resource whose `datadog.metric.as_type` is `count`, with a data point whose
///   `datadog.metric.as_type` is `rate`: a count of 5, with only `datadog.metric.as_type:count`. The resource attribute
///   replaces the data point attribute of its key.
fn resource_as_type_probes() -> Vec<ResourceMetrics> {
    vec![
        resource_metrics(
            resource(vec![kv("datadog.metric.as_type", string("rate"))]),
            None,
            vec![delta_sum(&name("map", "astype_resource"), 5.0, vec![])],
        ),
        resource_metrics(
            resource(vec![kv("datadog.metric.as_type", string("count"))]),
            None,
            vec![delta_sum(
                &name("map", "astype_precedence"),
                5.0,
                vec![kv("datadog.metric.as_type", string("rate"))],
            )],
        ),
    ]
}

/// The probes of the formats of tag values, in the profile with `resource_attributes_as_tags` of `true`. Each one is a
/// gauge with the area `map`.
///
/// Both receivers write every attribute value of a data point, a scope and a resource as `pcommon.Value.AsString`
/// writes it, and an empty value as `n/a`.
///
/// - `fmt_double`, whose data point has `ratio` of the double 1e-7 and `big` of the double 1e21: `ratio:1e-7` and
///   `big:1e+21`, with the exponent of an ES6 number.
/// - `fmt_composite`, whose data point has `list`, the array `x` and `y`, `obj`, the map `k` of `v`, and `blob`, the
///   bytes 1, 2 and 3: `list:["x","y"]`, `obj:{"k":"v"}` and `blob:AQID`, the JSON of the array and the map, and the
///   base64 of the bytes.
/// - `fmt_unset`, whose data point has two attributes with no value, `unset_none` with no value message and
///   `unset_empty` with an empty one: `unset_none:n/a` and `unset_empty:n/a`.
/// - `res_types`, with the resource attributes `custom.list`, the array `a` and `b`, `custom.map`, the map `k` of `v`,
///   `custom.blob`, the bytes 1, 2 and 3, `custom.ratio`, the double 1e-7, and `custom.unset`, with no value message:
///   `custom.list:["a","b"]`, `custom.map:{"k":"v"}`, `custom.blob:AQID`, `custom.ratio:1e-7` and `custom.unset:n/a`.
fn value_format_probes() -> Vec<ResourceMetrics> {
    let mapped = |id: &str, attributes: Vec<KeyValue>, point_attributes: Vec<KeyValue>| {
        probe(&name("map", id), attributes, point_attributes)
    };

    vec![
        mapped(
            "fmt_double",
            vec![],
            vec![kv("ratio", double(1e-7)), kv("big", double(1e21))],
        ),
        mapped(
            "fmt_composite",
            vec![],
            vec![
                kv("list", array(vec![string("x"), string("y")])),
                kv("obj", map(vec![kv("k", string("v"))])),
                kv("blob", bytes(&[1, 2, 3])),
            ],
        ),
        mapped(
            "fmt_unset",
            vec![],
            vec![absent_value("unset_none"), unset_value("unset_empty")],
        ),
        mapped(
            "res_types",
            vec![
                kv("custom.list", array(vec![string("a"), string("b")])),
                kv("custom.map", map(vec![kv("k", string("v"))])),
                kv("custom.blob", bytes(&[1, 2, 3])),
                kv("custom.ratio", double(1e-7)),
                absent_value("custom.unset"),
            ],
            vec![],
        ),
    ]
}

/// Sums with the name of the Agent's APM stats payload, which neither receiver sends as a series. One resource without
/// attributes holds a delta monotonic sum of 3, a cumulative non-monotonic sum of 4, and the envelope that a Collector
/// sends.
fn stats_payload_probes() -> Vec<ResourceMetrics> {
    vec![resource_metrics(
        None,
        None,
        vec![
            delta_sum(STATS_PAYLOAD_NAME, 3.0, vec![]),
            non_monotonic_sum(
                STATS_PAYLOAD_NAME,
                AggregationTemporality::Cumulative,
                vec![point(NOV_2023_NANOS, 4.0, vec![])],
            ),
            stats_payload_envelope(),
        ],
    )]
}

/// One request for `resource_attributes_fixture`, which holds every probe of the profile.
pub fn resource_attributes_fixture() -> Vec<u8> {
    let mut resources = mapping_probes();
    resources.extend(resource_as_type_probes());
    resources.extend(value_format_probes());
    resources.extend(stats_payload_probes());
    request(resources)
}

/// The name of a probe of the area `scope`.
fn scope_name(id: &str) -> String {
    name("scope", id)
}

/// A scope with the name `name`, the version `version`, and `attributes`.
fn scope(name: &str, version: &str, attributes: Vec<KeyValue>) -> Option<InstrumentationScope> {
    Some(InstrumentationScope {
        name: name.to_string(),
        version: version.to_string(),
        attributes,
        ..Default::default()
    })
}

/// The `ScopeMetrics` of a scope that holds the gauge `name` of value 1.
fn scope_gauge(scope: Option<InstrumentationScope>, name: &str) -> ScopeMetrics {
    ScopeMetrics {
        scope,
        metrics: vec![gauge(name, vec![point(ONE_SECOND_NANOS, 1.0, vec![])])],
        ..Default::default()
    }
}

/// The scope fixture: one resource with `service.name` of `otlp-test` and six scopes. Each scope holds one gauge. The
/// tags of a scope are the tags of its gauge only.
///
/// Every output has the tags `host:correctness-testing` and `service:otlp-test`.
///
/// - `otlp.scope.metric`, in the scope `my-instrument` of version `1.0.0`, with the attribute `scope.attr` of
///   `scope-value`: `instrumentation_scope:my-instrument`, `instrumentation_scope_version:1.0.0` and
///   `scope.attr:scope-value`.
/// - `scope.empty`, in a scope whose name and version are empty, with the attribute `scope.attr` of the empty string:
///   `instrumentation_scope:n/a`, `instrumentation_scope_version:n/a` and `scope.attr:n/a`. A tag cannot end with a
///   colon, so an empty value is `n/a`.
/// - `scope.absent`, in a `ScopeMetrics` with no scope: `instrumentation_scope:n/a` and
///   `instrumentation_scope_version:n/a`.
/// - `scope.first`, in the scope `scope-one` of version `1`, with the attribute `scope.first.attr` of `one`, and
///   `scope.second`, in the scope `scope-two` of version `2`, with the attribute `scope.second.attr` of `two`. Both
///   scopes are in the same resource. Each gauge has the tags of its own scope, and none of the other.
/// - `scope.types`, in the scope `typed` of version `1.0.0`, with an attribute of each value type: `scope.int` of the
///   integer 4, `scope.bool` of true, `scope.double` of 1e-7, `scope.list`, the array `a` and `b`, `scope.map`, the map
///   `k` of `v`, `scope.bytes`, the bytes 1, 2 and 3, and `scope.unset`, with no value message:
///   `instrumentation_scope:typed`, `instrumentation_scope_version:1.0.0`, `scope.int:4`, `scope.bool:true`,
///   `scope.double:1e-7`, `scope.list:["a","b"]`, `scope.map:{"k":"v"}`, `scope.bytes:AQID` and `scope.unset:n/a`.
pub fn scope_metadata_fixture() -> Vec<u8> {
    let attribute = |key: &str, value: &str| kv(key, string(value));

    request(vec![ResourceMetrics {
        resource: resource(vec![attribute("service.name", "otlp-test")]),
        scope_metrics: vec![
            scope_gauge(
                scope("my-instrument", "1.0.0", vec![attribute("scope.attr", "scope-value")]),
                "otlp.scope.metric",
            ),
            scope_gauge(scope("", "", vec![attribute("scope.attr", "")]), &scope_name("empty")),
            scope_gauge(None, &scope_name("absent")),
            scope_gauge(
                scope("scope-one", "1", vec![attribute("scope.first.attr", "one")]),
                &scope_name("first"),
            ),
            scope_gauge(
                scope("scope-two", "2", vec![attribute("scope.second.attr", "two")]),
                &scope_name("second"),
            ),
            scope_gauge(
                scope(
                    "typed",
                    "1.0.0",
                    vec![
                        kv("scope.int", int(4)),
                        kv("scope.bool", boolean(true)),
                        kv("scope.double", double(1e-7)),
                        kv("scope.list", array(vec![string("a"), string("b")])),
                        kv("scope.map", map(vec![kv("k", string("v"))])),
                        kv("scope.bytes", bytes(&[1, 2, 3])),
                        absent_value("scope.unset"),
                    ],
                ),
                &scope_name("types"),
            ),
        ],
        ..Default::default()
    }])
}

/// Four gauge points that differ only by resource host, starting with an empty resource, and a delta histogram.
///
/// The gauges are the points of `otlphost.metric`. Both receivers add the configured tag to each series. The histogram
/// `otlpprobe.mlabel.configured.histogram` has no resource, so its sketch has the host `correctness-testing` and the
/// configured tag.
pub fn configured_tags_fixture() -> Vec<u8> {
    request(vec![
        host_gauge(resource(vec![]), 1.0),
        host_gauge(host_name(""), 2.0),
        host_gauge(host_name("correctness-testing"), 3.0),
        host_gauge(host_name("custom"), 4.0),
        resource_metrics(
            None,
            None,
            vec![delta_histogram(
                &name("configured", "histogram"),
                NOV_2023_NANOS,
                NOV_2023_NANOS + 10 * ONE_SECOND_NANOS,
            )],
        ),
    ])
}

/// One request with the gauge `spaced_gauge` and the delta histogram `spaced_sketch`, both of the area `gap`. Each has
/// one point and no attributes.
///
/// The case sets `otlp_config.metrics.tags` to a tag, a tag after a comma and a space, and a tag after an empty token.
/// Neither receiver sends a tag for the empty token. The Agent sends the tag after the space with the space, and ADP
/// trims it.
pub fn configured_tags_spacing_fixture() -> Vec<u8> {
    request(vec![
        probe(&name("gap", "spaced_gauge"), vec![], vec![]),
        resource_metrics(
            None,
            None,
            vec![attributed_histogram(&name("gap", "spaced_sketch"), vec![])],
        ),
    ])
}

/// The resource of the probes that the V3 fixture adds: a host, a core mapping, and the container mappings.
fn mapped_resource() -> Option<Resource> {
    resource(vec![
        kv("service.name", string("otlp-test")),
        kv("host.name", string("v3-host")),
        kv("deployment.environment.name", string("production")),
        kv("container.id", string("v3-container")),
        kv("k8s.namespace.name", string("v3-ns")),
    ])
}

/// The probes that the V3 fixture adds, each in a resource with `mapped_resource`: the gauge `otlpprobe.v3.series.mapped`
/// and the delta histogram `otlpprobe.v3.sketch.mapped`. Both have the tags `host:v3-host`, `service:otlp-test`,
/// `env:production`, `container_id:v3-container` and `kube_namespace:v3-ns`, which both receivers write in the V3
/// encoding as in the V2 one.
///
/// The point of each probe has the attribute `device` of `eth0`, which gives the tag `device:eth0`. In the V3 encoding,
/// both receivers move the tag of a series to a `device` resource, which the comparison does not read, so the series
/// has no `device` tag. The sketch keeps `device:eth0` as a tag.
pub fn v3_mapped_probes() -> ResourceMetrics {
    let device = || vec![kv("device", string("eth0"))];

    ResourceMetrics {
        resource: mapped_resource(),
        scope_metrics: vec![ScopeMetrics {
            metrics: vec![
                gauge("otlpprobe.v3.series.mapped", vec![point(NOV_2023_NANOS, 1.0, device())]),
                attributed_histogram("otlpprobe.v3.sketch.mapped", device()),
            ],
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use otlp_protos::opentelemetry::proto::{
        collector::metrics::v1::ExportMetricsServiceRequest,
        metrics::v1::{metric::Data, number_data_point, NumberDataPoint},
    };
    use prost::Message as _;

    use super::*;

    fn metrics(request: Vec<u8>) -> Vec<(Option<Resource>, Metric)> {
        ExportMetricsServiceRequest::decode(request.as_slice())
            .unwrap()
            .resource_metrics
            .into_iter()
            .flat_map(|resource| {
                resource
                    .scope_metrics
                    .into_iter()
                    .flat_map(move |scope| scope.metrics)
                    .map(move |metric| (resource.resource.clone(), metric))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn names(request: Vec<u8>) -> Vec<String> {
        metrics(request).into_iter().map(|(_, metric)| metric.name).collect()
    }

    /// The number of points of a metric.
    fn points(metric: &Metric) -> usize {
        match metric.data.as_ref().expect("a probe has data") {
            Data::Gauge(gauge) => gauge.data_points.len(),
            Data::Sum(sum) => sum.data_points.len(),
            Data::Histogram(histogram) => histogram.data_points.len(),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn assert_unique(names: &[String]) {
        let unique = names.iter().collect::<HashSet<_>>();
        assert_eq!(unique.len(), names.len(), "{names:?}");
    }

    #[test]
    fn every_name_of_the_label_fixtures_is_unique_and_none_is_a_prefix_of_another() {
        for fixture in [
            kafka_parity_fixture(),
            core_resource_attributes_fixture(),
            resource_attributes_fixture(),
            scope_metadata_fixture(),
            configured_tags_spacing_fixture(),
        ] {
            // The sums of the APM stats payload share a name, because the receiver acts on it.
            let names = names(fixture)
                .into_iter()
                .filter(|name| name != STATS_PAYLOAD_NAME)
                .collect::<Vec<_>>();
            assert_unique(&names);
        }

        for fixture in [
            core_resource_attributes_fixture(),
            resource_attributes_fixture(),
            scope_metadata_fixture(),
            configured_tags_spacing_fixture(),
        ] {
            let probes = names(fixture)
                .into_iter()
                .filter(|name| name.starts_with("otlpprobe.mlabel."))
                .collect::<Vec<_>>();
            for probe in &probes {
                let prefixed = probes.iter().filter(|other| other.starts_with(probe.as_str())).count();
                assert_eq!(prefixed, 1, "{probe} is a prefix of another probe");
            }
        }
    }

    #[test]
    fn the_kafka_fixture_holds_the_points_that_the_case_counts_under_each_prefix() {
        let metrics = metrics(kafka_parity_fixture());
        let count = |prefix: &str| {
            metrics
                .iter()
                .filter(|(_, metric)| metric.name.starts_with(prefix))
                .map(|(_, metric)| points(metric))
                .sum::<usize>()
        };

        assert_eq!(count("kafka."), 17);
        assert_eq!(count("jvm."), 5);
        assert_eq!(count("process."), 4);
        assert_eq!(count("otel."), 1);
        assert_eq!(count("runtime."), 1);
        assert_eq!(count("system."), 1);
    }

    #[test]
    fn the_kafka_fixture_has_every_name_of_the_agent_collision_list() {
        let names = names(kafka_parity_fixture());
        for collision in [
            "kafka.producer.request-rate",
            "kafka.producer.response-rate",
            "kafka.producer.request-latency-avg",
            "kafka.consumer.fetch-size-avg",
            "kafka.producer.compression-rate",
            "kafka.producer.record-retry-rate",
            "kafka.producer.record-send-rate",
            "kafka.producer.record-error-rate",
        ] {
            assert!(names.iter().any(|name| name == collision), "{collision}");
        }
        assert!(names.iter().any(|name| name == "kafka.producer.byte-rate"));
    }

    #[test]
    fn the_profiles_of_resource_attributes_share_the_mapping_probes() {
        let core = names(core_resource_attributes_fixture());
        let as_tags = names(resource_attributes_fixture());
        let shared = mapping_probes().len();

        assert_eq!(core[..shared], as_tags[..shared]);
        assert!(core[..shared]
            .iter()
            .all(|name| name.starts_with("otlpprobe.mlabel.map.")));
    }

    #[test]
    fn a_mapping_probe_has_one_gauge_with_one_point() {
        for (_, metric) in metrics(request(mapping_probes())) {
            assert!(matches!(metric.data, Some(Data::Gauge(_))), "{}", metric.name);
            assert_eq!(points(&metric), 1, "{}", metric.name);
        }
    }

    #[test]
    fn the_scope_fixture_has_six_scopes_in_one_resource() {
        let request = ExportMetricsServiceRequest::decode(scope_metadata_fixture().as_slice()).unwrap();

        assert_eq!(request.resource_metrics.len(), 1);
        let scopes = &request.resource_metrics[0].scope_metrics;
        assert_eq!(scopes.len(), 6);
        assert_eq!(scopes.iter().filter(|scope| scope.scope.is_none()).count(), 1);
    }

    #[test]
    fn a_point_of_a_number_probe_has_a_double_value() {
        for (_, metric) in metrics(kafka_parity_fixture()) {
            let points: Vec<NumberDataPoint> = match metric.data.expect("a probe has data") {
                Data::Gauge(gauge) => gauge.data_points,
                Data::Sum(sum) => sum.data_points,
                other => panic!("unexpected {other:?}"),
            };
            for point in points {
                assert!(matches!(point.value, Some(number_data_point::Value::AsDouble(_))));
            }
        }
    }
}
