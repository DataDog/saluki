//! The host fixtures: OTLP metrics whose resources name a host in different ways.
//!
//! A receiver takes the host of a series from the attributes of its resource. It applies a fixed list of rules in
//! order, and the first rule that applies wins. A resource that no rule gives a host gets the hostname of the Agent.
//! Both receivers must resolve the same host for every resource of these fixtures.
//!
//! The fixture of the `otlp-metrics-host` case holds these gauges:
//!
//! - `otlphost.metric`: six resources with different hosts, such as the Agent's hostname, a custom host, and Azure
//!   precedence. The value of a gauge identifies its resource.
//! - `otlpsource.<case>`: one gauge for each serverless source and each type of a literal `host`. See `source_cases`.
//! - `otlphost.chain.<rung>`: one gauge for each rule of the host order. See `chain_cases`.
//! - `otlphost.filter.named` and `otlphost.filter.tagged`: a gauge and a delta sum that the case's DogStatsD filter
//!   settings name. See `filter_probes`.

use otlp_protos::opentelemetry::proto::{
    common::v1::KeyValue,
    metrics::v1::{AggregationTemporality, ResourceMetrics},
};

use super::{
    aws_lambda_attributes, gauge, host_gauge, host_name, monotonic_sum, point, point_time, request, resource,
    resource_metrics, unit_gauge, ONE_SECOND_NANOS,
};
use crate::common::{boolean, double, int, kv, string};

/// The task ARN of an ECS Fargate resource.
const TASK_ARN: &str = "arn:aws:ecs:us-east-1:123456789012:task/test-cluster/test-task-id";

/// Attributes with the given string values.
fn strings(pairs: &[(&str, &str)]) -> Vec<KeyValue> {
    pairs.iter().map(|(key, value)| kv(key, string(value))).collect()
}

/// Host fallbacks: no resource, an empty `host.name`, the Agent's own hostname, and a custom one, then Azure VM-ID
/// precedence over `host.name` and the `host.name` fallback without a VM ID. Then one `otlpsource.<case>` gauge per
/// source case, one `otlphost.chain.<rung>` gauge per rung of the host order, and the two filter probes.
pub fn host_fixture() -> Vec<u8> {
    let mut resources = vec![
        host_gauge(None, 1.0),
        host_gauge(host_name(""), 2.0),
        host_gauge(host_name("correctness-testing"), 3.0),
        host_gauge(host_name("custom"), 4.0),
        host_gauge(
            resource(vec![
                kv("cloud.provider", string("azure")),
                kv("host.id", string("azure-vm-id")),
                kv("host.name", string("azure-host-name")),
            ]),
            5.0,
        ),
        host_gauge(
            resource(vec![
                kv("cloud.provider", string("azure")),
                kv("host.name", string("azure-host-name")),
            ]),
            6.0,
        ),
    ];
    resources.extend(source_cases().into_iter().map(|(name, attributes)| {
        resource_metrics(
            resource(attributes),
            None,
            vec![unit_gauge(&format!("otlpsource.{name}"))],
        )
    }));
    resources.extend(chain_cases().into_iter().map(|(name, attributes)| {
        resource_metrics(
            resource(attributes),
            None,
            vec![unit_gauge(&format!("otlphost.chain.{name}"))],
        )
    }));
    resources.push(filter_probes());
    request(resources)
}

/// The resource attributes of an Azure platform, with a complete identity.
fn azure_identity(platform: &str) -> Vec<KeyValue> {
    strings(&[
        ("cloud.platform", platform),
        ("service.name", "fixture-app"),
        ("cloud.account.id", "sub-1"),
        ("azure.resource_group.name", "rg-1"),
    ])
}

/// The resource attributes of a GCP platform, with a complete identity.
fn gcp_identity(platform: &str) -> Vec<KeyValue> {
    strings(&[
        ("cloud.platform", platform),
        ("cloud.account.id", "project-1"),
        ("cloud.region", "us-central1"),
        ("faas.name", "svc-1"),
        ("faas.instance", "instance-1"),
        ("faas.version", "rev-1"),
    ])
}

/// Source cases for `host_fixture`, each named for its gauge.
///
/// Serverless sources have no host. An incomplete identity falls back to `host.name`, except on Cloud Run, which never
/// falls back. A literal `host` of any type takes precedence over `host.name`.
fn source_cases() -> Vec<(&'static str, Vec<KeyValue>)> {
    let without = |mut attributes: Vec<KeyValue>, key: &str| {
        attributes.retain(|attribute| attribute.key != key);
        attributes
    };
    let with_host = |mut attributes: Vec<KeyValue>| {
        attributes.push(kv("host.name", string("source-host")));
        attributes
    };

    vec![
        ("host_name", with_host(vec![])),
        ("azure_functions", with_host(azure_identity("azure.functions"))),
        (
            "azure_functions_incomplete",
            with_host(without(azure_identity("azure.functions"), "azure.resource_group.name")),
        ),
        ("azure_app_service", with_host(azure_identity("azure.app_service"))),
        (
            "azure_app_service_incomplete",
            with_host(without(azure_identity("azure.app_service"), "cloud.account.id")),
        ),
        ("azure_container_apps", {
            let mut attributes = with_host(azure_identity("azure.container_apps"));
            attributes.push(kv("azure.container_app.instance.id", string("replica-1")));
            attributes
        }),
        (
            "azure_container_apps_no_replica",
            with_host(azure_identity("azure.container_apps")),
        ),
        ("aws_lambda", aws_lambda_attributes()),
        ("gcp_cloud_run", with_host(gcp_identity("gcp_cloud_run"))),
        ("gcp_cloud_functions", with_host(gcp_identity("gcp_cloud_functions"))),
        ("gcp_cloud_run_job", {
            let mut attributes = with_host(gcp_identity("gcp_cloud_run"));
            attributes.push(kv("gcp.cloud_run.job.execution", string("job-1")));
            attributes
        }),
        (
            "gcp_cloud_run_incomplete",
            with_host(without(gcp_identity("gcp_cloud_run"), "faas.instance")),
        ),
        (
            "gcp_cloud_run_incomplete_no_host",
            without(gcp_identity("gcp_cloud_run"), "faas.instance"),
        ),
        ("unknown_platform_no_host", strings(&[("cloud.platform", "other")])),
        (
            "non_string_datadog_host_name",
            with_host(vec![kv("datadog.host.name", int(1))]),
        ),
        ("literal_host_int", with_host(vec![kv("host", int(5))])),
        ("literal_host_bool", with_host(vec![kv("host", boolean(true))])),
        ("literal_host_double", with_host(vec![kv("host", double(1.5))])),
    ]
}

/// Chain cases for `host_fixture`, each named for its gauge. Each case isolates one rule of the host order.
///
/// A receiver applies these rules in order, and the first one that applies wins:
///
/// 1. A serverless source, such as Azure Functions or Cloud Run, or an ECS Fargate task with an ARN. The source is not
///    a host, so the series has no host. A Fargate launch type matches without regard to case.
/// 2. The literal `host` attribute.
/// 3. `datadog.host.name`.
/// 4. The launch type `fargate`, which matches with case. It stops the resolution, so the series gets the hostname of
///    the Agent.
/// 5. The rule of the cloud provider: AWS reads `host.id`, GCP reads `host.name` and the project, and Azure reads
///    `host.id` and then `host.name`.
/// 6. The Kubernetes node, with its cluster when there is one.
/// 7. `host.id`.
/// 8. `host.name`.
///
/// A candidate that names the local machine, such as `localhost`, is no host and does not fall through to the next
/// rule. A resource that no rule gives a host gets the hostname of the Agent. The cases are:
///
/// - `literal_host`: rule 2, ahead of `datadog.host.name` and `host.name`.
/// - `dd_host_name`: rule 3, ahead of the cloud provider, the node, `host.id` and `host.name`.
/// - `k8s_node_cluster`: rule 6 with a cluster. The host is `node-1-prod`.
/// - `k8s_node`: rule 6 without a cluster.
/// - `host_id`: rule 7, ahead of `host.name`.
/// - `aws_before_k8s`: rule 5 for AWS, ahead of the node. The host is `host.id`.
/// - `unsupported_cloud`: a provider with no rule of its own, so the resolution goes on to `host.id`.
/// - `localhost`: `host.name` names the local machine. The host is the Agent's.
/// - `localhost_dd`: `datadog.host.name` names the local machine, and `host.name` is valid. The host is the Agent's,
///   because the invalid candidate does not fall through.
/// - `dd_hostname`: `_dd.hostname`, which only traces read. The host is the Agent's.
/// - `ec2_no_host_id`: AWS with `host.name` and no `host.id`. The host is the Agent's.
/// - `gcp_no_account`: GCP with `host.name` and no project. The host is the Agent's.
/// - `fargate_no_arn`: rule 4, with no task ARN for rule 1. The host is the Agent's, although `host.name` and `host.id`
///   are present.
/// - `fargate_upper`: rule 1 with the launch type in capitals. The task is the source, so there is no host.
/// - `fargate_upper_no_arn`: the same launch type with no task ARN. Rule 4 does not match capitals, so the host is
///   `host.name`.
/// - `serverless_literal_host`: a Cloud Run service with a literal `host`. The service is the source, so there is no
///   host.
/// - `serverless_dd_host`: an Azure Functions app with `datadog.host.name`. The app is the source, so there is no host.
fn chain_cases() -> Vec<(&'static str, Vec<KeyValue>)> {
    let with = |mut attributes: Vec<KeyValue>, more: &[(&str, &str)]| {
        attributes.extend(strings(more));
        attributes
    };

    vec![
        (
            "literal_host",
            strings(&[
                ("host", "h-literal"),
                ("datadog.host.name", "h-dd"),
                ("host.name", "h-semconv"),
            ]),
        ),
        (
            "dd_host_name",
            strings(&[
                ("datadog.host.name", "dd-override"),
                ("cloud.provider", "aws"),
                ("host.id", "i-0abc"),
                ("k8s.node.name", "node-1"),
                ("host.name", "h"),
            ]),
        ),
        (
            "k8s_node_cluster",
            strings(&[
                ("k8s.node.name", "node-1"),
                ("k8s.cluster.name", "prod"),
                ("host.name", "h"),
            ]),
        ),
        ("k8s_node", strings(&[("k8s.node.name", "node-2"), ("host.name", "h")])),
        ("host_id", strings(&[("host.id", "hid-1"), ("host.name", "hname-1")])),
        (
            "aws_before_k8s",
            strings(&[
                ("cloud.provider", "aws"),
                ("host.id", "i-0def"),
                ("k8s.node.name", "node-3"),
                ("host.name", "h"),
            ]),
        ),
        (
            "unsupported_cloud",
            strings(&[
                ("cloud.provider", "alibaba_cloud"),
                ("host.id", "ali-1"),
                ("host.name", "h"),
            ]),
        ),
        ("localhost", strings(&[("host.name", "localhost")])),
        (
            "localhost_dd",
            strings(&[("datadog.host.name", "127.0.0.1"), ("host.name", "valid-host")]),
        ),
        ("dd_hostname", strings(&[("_dd.hostname", "from-dd")])),
        (
            "ec2_no_host_id",
            strings(&[("cloud.provider", "aws"), ("host.name", "ip-1-2-3-4.ec2.internal")]),
        ),
        (
            "gcp_no_account",
            strings(&[("cloud.provider", "gcp"), ("host.name", "a.b.c.d")]),
        ),
        (
            "fargate_no_arn",
            strings(&[("aws.ecs.launchtype", "fargate"), ("host.name", "h"), ("host.id", "id")]),
        ),
        (
            "fargate_upper",
            strings(&[
                ("aws.ecs.launchtype", "FARGATE"),
                ("aws.ecs.task.arn", TASK_ARN),
                ("host.name", "h"),
            ]),
        ),
        (
            "fargate_upper_no_arn",
            strings(&[("aws.ecs.launchtype", "FARGATE"), ("host.name", "h")]),
        ),
        (
            "serverless_literal_host",
            with(gcp_identity("gcp_cloud_run"), &[("host", "serverless-literal")]),
        ),
        (
            "serverless_dd_host",
            with(
                azure_identity("azure.functions"),
                &[("datadog.host.name", "serverless-forced")],
            ),
        ),
    ]
}

/// The metrics `otlphost.filter.named` and `otlphost.filter.tagged`, each with the point attributes `drop_me` and
/// `keep_me`. The case configures a DogStatsD metric filter for the first name, and a tag filter that removes `drop_me`
/// from the second. A receiver of OTLP metrics applies neither filter.
///
/// The first is a gauge, because a metric filter removes a metric of any type. The second is a delta sum, which a
/// receiver reports as a count. A tag filter changes only counts and sketches, so a gauge would keep its tag even if
/// the filter did apply.
fn filter_probes() -> ResourceMetrics {
    let attributes = || strings(&[("drop_me", "x"), ("keep_me", "y")]);
    let metrics = vec![
        gauge(
            "otlphost.filter.named",
            vec![point(ONE_SECOND_NANOS, 1.0, attributes())],
        ),
        monotonic_sum(
            "otlphost.filter.tagged",
            AggregationTemporality::Delta,
            vec![point(point_time(1), 1.0, attributes())],
        ),
    ];
    resource_metrics(None, None, metrics)
}

#[cfg(test)]
mod tests {
    use otlp_protos::opentelemetry::proto::{
        collector::metrics::v1::ExportMetricsServiceRequest, metrics::v1::metric::Data,
    };
    use prost::Message as _;

    use super::*;

    /// The names of the metrics of a request, in order.
    fn names(request: Vec<u8>) -> Vec<String> {
        ExportMetricsServiceRequest::decode(request.as_slice())
            .unwrap()
            .resource_metrics
            .into_iter()
            .flat_map(|resource| resource.scope_metrics)
            .flat_map(|scope| scope.metrics)
            .map(|metric| metric.name)
            .collect()
    }

    #[test]
    fn each_probe_has_its_own_series_name() {
        let mut names = names(host_fixture());
        names.retain(|name| name != "otlphost.metric");
        let total = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), total);
    }

    #[test]
    fn the_fixture_has_the_series_that_the_case_counts() {
        // The `otlp-metrics-host` case expects `min_series` to be the 4 hosts of `otlphost.metric` and every other
        // probe.
        let names = names(host_fixture());
        let count = |prefix: &str| names.iter().filter(|name| name.starts_with(prefix)).count();

        assert_eq!(count("otlpsource."), 18);
        assert_eq!(count("otlphost.chain."), 17);
        assert_eq!(count("otlphost.filter."), 2);
    }

    #[test]
    fn the_tag_filter_probe_is_a_delta_sum_that_a_tag_filter_changes() {
        // A tag filter changes only counts and sketches, so a gauge could not show that a filter applies.
        let request = ExportMetricsServiceRequest::decode(host_fixture().as_slice()).unwrap();
        let metrics = request
            .resource_metrics
            .into_iter()
            .flat_map(|resource| resource.scope_metrics)
            .flat_map(|scope| scope.metrics)
            .collect::<Vec<_>>();
        let probe = |name: &str| metrics.iter().find(|metric| metric.name == name).unwrap();

        match probe("otlphost.filter.tagged").data.as_ref().unwrap() {
            Data::Sum(sum) => assert_eq!(sum.aggregation_temporality, AggregationTemporality::Delta as i32),
            other => panic!("the tag filter probe must be a sum, not {other:?}"),
        }
        assert!(matches!(
            probe("otlphost.filter.named").data.as_ref().unwrap(),
            Data::Gauge(_)
        ));
    }
}
