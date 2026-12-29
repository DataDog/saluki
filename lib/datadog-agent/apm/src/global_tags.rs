//! The trace-agent's global tags.
//!
//! The trace-agent computes one map of global tags from its environment when it starts, and writes the map onto every
//! trace it processes. [`trace_global_tags`] computes the same map, as the trace-agent's `computeGlobalTags` does:
//!
//! - In Azure App Service, the map holds the `aas.*` tags that describe the site.
//! - In an ECS managed-instances sidecar, the map holds the chunk origin [`ECS_MANAGED_INSTANCES_ORIGIN`] under
//!   [`ORIGIN_KEY`].
//! - Everywhere else, the map is empty.
//!
//! No configuration setting changes the map.
//!
//! See <https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/config/config.go#L830-L840>.

use std::collections::BTreeMap;

/// The key of the global tag that holds the chunk origin instead of a span tag.
pub const ORIGIN_KEY: &str = "_dd.origin";

/// The chunk origin of traces in an ECS managed-instances sidecar.
pub const ECS_MANAGED_INSTANCES_ORIGIN: &str = "ecs_managed_instances";

// The Azure App Service tag keys. See
// https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/traceutil/azure.go#L17-L29.

/// The Azure App Service tag that holds the instance ID.
pub const AAS_INSTANCE_ID: &str = "aas.environment.instance_id";

/// The Azure App Service tag that holds the instance name.
pub const AAS_INSTANCE_NAME: &str = "aas.environment.instance_name";

/// The Azure App Service tag that holds the operating system, as Go's `runtime.GOOS` names it.
pub const AAS_OPERATING_SYSTEM: &str = "aas.environment.os";

/// The Azure App Service tag that holds the language runtime of the site.
pub const AAS_RUNTIME: &str = "aas.environment.runtime";

/// The Azure App Service tag that holds the version of the Datadog extension, on Windows only.
pub const AAS_EXTENSION_VERSION: &str = "aas.environment.extension_version";

/// The Azure App Service tag that holds the Azure Functions runtime version, in a function app only.
pub const AAS_FUNCTION_RUNTIME: &str = "aas.environment.function_runtime";

/// The Azure App Service tag that holds the resource group.
pub const AAS_RESOURCE_GROUP: &str = "aas.resource.group";

/// The Azure App Service tag that holds the Azure resource ID of the site.
pub const AAS_RESOURCE_ID: &str = "aas.resource.id";

/// The Azure App Service tag that holds the kind of site: `app` or `functionapp`.
pub const AAS_SITE_KIND: &str = "aas.site.kind";

/// The Azure App Service tag that holds the site name.
pub const AAS_SITE_NAME: &str = "aas.site.name";

/// The Azure App Service tag that holds the type of site, which is always `app`.
pub const AAS_SITE_TYPE: &str = "aas.site.type";

/// The Azure App Service tag that holds the subscription ID.
pub const AAS_SUBSCRIPTION_ID: &str = "aas.subscription.id";

const UNKNOWN: &str = "unknown";
const APP_SERVICE: &str = "app";

/// Returns the trace-agent's global tags for the environment of this process.
///
/// A variable that is set to a value that isn't UTF-8 still counts as set.
pub fn trace_global_tags() -> BTreeMap<String, String> {
    let goos = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    trace_global_tags_from(
        |key| std::env::var_os(key).map(|value| value.to_string_lossy().into_owned()),
        goos,
    )
}

/// Returns the trace-agent's global tags for the environment that `env` reads, on the operating system `goos`.
///
/// `env` returns `None` for a variable that isn't set, and `goos` uses the names of Go's `runtime.GOOS`. Azure App
/// Service takes precedence over an ECS managed-instances sidecar.
pub fn trace_global_tags_from(env: impl Fn(&str) -> Option<String>, goos: &str) -> BTreeMap<String, String> {
    if in_azure_app_services(&env) {
        return app_services_tags(&env, goos);
    }

    let mut tags = BTreeMap::new();
    if in_ecs_managed_instances_sidecar(&env) {
        tags.insert(ORIGIN_KEY.to_owned(), ECS_MANAGED_INSTANCES_ORIGIN.to_owned());
    }
    tags
}

/// Returns `true` if a variable that Azure App Service sets is present, even with an empty value.
///
/// See <https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/config/config.go#L1001-L1005>.
fn in_azure_app_services(env: &impl Fn(&str) -> Option<String>) -> bool {
    env("WEBSITE_STACK").is_some() || env("WEBSITE_APPSERVICEAPPLOGS_TRACE_ENABLED").is_some()
}

/// Returns `true` if the process runs as a sidecar in ECS managed instances.
///
/// The trace-agent compares the raw variables exactly. It doesn't read the `ecs_deployment_mode` setting.
///
/// See <https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/config/config.go#L1007-L1009>.
fn in_ecs_managed_instances_sidecar(env: &impl Fn(&str) -> Option<String>) -> bool {
    env("DD_ECS_DEPLOYMENT_MODE").as_deref() == Some("sidecar")
        && env("AWS_EXECUTION_ENV").as_deref() == Some("AWS_ECS_MANAGED_INSTANCES")
}

/// Returns the Azure App Service tags.
///
/// The base tags are present even when their variables are unset.
///
/// See <https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/traceutil/azure.go#L43-L100>.
fn app_services_tags(env: &impl Fn(&str) -> Option<String>, goos: &str) -> BTreeMap<String, String> {
    let value = |key: &str| env(key).unwrap_or_default();
    let value_or_unknown = |key: &str| env(key).unwrap_or_else(|| UNKNOWN.to_owned());

    let site_name = value("WEBSITE_SITE_NAME");
    let resource_group = value("WEBSITE_RESOURCE_GROUP");
    let subscription_id = parse_subscription_id(&value("WEBSITE_OWNER_NAME"));
    let resource_id = compile_resource_id(&subscription_id, &resource_group, &site_name);

    let mut tags = BTreeMap::from([
        (AAS_INSTANCE_ID, value_or_unknown("WEBSITE_INSTANCE_ID")),
        (AAS_INSTANCE_NAME, value_or_unknown("COMPUTERNAME")),
        (AAS_OPERATING_SYSTEM, goos.to_owned()),
        (AAS_RUNTIME, runtime(env, goos).to_owned()),
        (AAS_RESOURCE_GROUP, resource_group),
        (AAS_RESOURCE_ID, resource_id),
        (AAS_SITE_KIND, APP_SERVICE.to_owned()),
        (AAS_SITE_NAME, site_name),
        (AAS_SITE_TYPE, APP_SERVICE.to_owned()),
        (AAS_SUBSCRIPTION_ID, subscription_id),
    ]);

    if goos == "windows" {
        let extension_version = [
            "DD_AAS_EXTENSION_VERSION",
            "DD_AAS_JAVA_EXTENSION_VERSION",
            "DD_AAS_DOTNET_EXTENSION_VERSION",
        ]
        .into_iter()
        .map(value)
        .find(|version| !version.is_empty());
        if let Some(version) = extension_version {
            tags.insert(AAS_EXTENSION_VERSION, version);
        }
    }

    if let Some(worker_runtime) = env("FUNCTIONS_WORKER_RUNTIME") {
        tags.insert(AAS_RUNTIME, worker_runtime);
        tags.insert(AAS_FUNCTION_RUNTIME, value("FUNCTIONS_EXTENSION_VERSION"));
        tags.insert(AAS_SITE_KIND, "functionapp".to_owned());
    }

    tags.into_iter().map(|(key, value)| (key.to_owned(), value)).collect()
}

/// Returns the language runtime of the site, inferred from the variables that Azure App Service sets.
///
/// See <https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/traceutil/azure.go#L102-L152>.
fn runtime(env: &impl Fn(&str) -> Option<String>, goos: &str) -> &'static str {
    let value = |key: &str| env(key).unwrap_or_default();
    match goos {
        // Windows sites run only Java, Node.js, and .NET, and no variable names .NET.
        "windows" if value("WEBSITE_STACK") == "JAVA" => "Java",
        "windows" if !value("WEBSITE_NODE_DEFAULT_VERSION").is_empty() => "Node.js",
        "windows" => ".NET",
        "linux" | "darwin" | "aix" => match value("WEBSITE_STACK").as_str() {
            "DOCKER" => "Container",
            "" if !value("DOCKER_SERVER_VERSION").is_empty() => "Container",
            "NODE" => "Node.js",
            "PYTHON" => "Python",
            "JAVA" | "TOMCAT" => "Java",
            "DOTNETCORE" => ".NET",
            "PHP" => "PHP",
            _ => UNKNOWN,
        },
        _ => UNKNOWN,
    }
}

/// Returns the subscription ID: the part of the owner name before the first `+`, or an empty string when there is no
/// `+`.
///
/// See <https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/traceutil/azure.go#L154-L160>.
fn parse_subscription_id(owner_name: &str) -> String {
    owner_name
        .split_once('+')
        .map(|(subscription_id, _)| subscription_id.to_owned())
        .unwrap_or_default()
}

/// Returns the Azure resource ID of the site, or an empty string when any of its parts is empty.
///
/// See <https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/traceutil/azure.go#L162-L168>.
fn compile_resource_id(subscription_id: &str, resource_group: &str, site_name: &str) -> String {
    if subscription_id.is_empty() || resource_group.is_empty() || site_name.is_empty() {
        return String::new();
    }
    format!(
        "/subscriptions/{subscription_id}/resourcegroups/{resource_group}/providers/microsoft.web/sites/{site_name}"
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    type EnvVars<'a> = &'a [(&'a str, &'a str)];

    fn tags_for(vars: EnvVars<'_>, goos: &str) -> BTreeMap<String, String> {
        let env: HashMap<String, String> = vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        trace_global_tags_from(|key| env.get(key).cloned(), goos)
    }

    fn owned<const N: usize>(pairs: [(&str, &str); N]) -> BTreeMap<String, String> {
        pairs.into_iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
    }

    fn tag<'a>(tags: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
        tags.get(key).map(String::as_str)
    }

    /// The environment of the trace-agent's `TestGetAppServiceTags`.
    const MOCK_APP_SERVICE_ENV: [(&str, &str); 8] = [
        ("WEBSITE_SITE_NAME", "site-name-test"),
        (
            "WEBSITE_OWNER_NAME",
            "00000000-0000-0000-0000-000000000000+apm-dotnet-EastUSwebspace-Linux",
        ),
        ("WEBSITE_RESOURCE_GROUP", "test-resource-group"),
        ("WEBSITE_INSTANCE_ID", "1234abcd"),
        ("COMPUTERNAME", "test-instance"),
        ("WEBSITE_STACK", "NODE"),
        ("WEBSITE_NODE_DEFAULT_VERSION", "~18"),
        ("FUNCTIONS_EXTENSION_VERSION", "~4"),
    ];

    // Ported from the trace-agent's `TestGetAppServiceTags`. See
    // https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/traceutil/azure_test.go#L27-L48.
    #[test]
    fn app_service_tags_match_the_agent() {
        let linux = tags_for(&MOCK_APP_SERVICE_ENV, "linux");
        let mut function_env = MOCK_APP_SERVICE_ENV.to_vec();
        function_env.push(("FUNCTIONS_WORKER_RUNTIME", "node"));
        let function_app = tags_for(&function_env, "linux");

        let expected = owned([
            (AAS_INSTANCE_ID, "1234abcd"),
            (AAS_INSTANCE_NAME, "test-instance"),
            (AAS_OPERATING_SYSTEM, "linux"),
            (AAS_RUNTIME, "Node.js"),
            (AAS_RESOURCE_GROUP, "test-resource-group"),
            (
                AAS_RESOURCE_ID,
                "/subscriptions/00000000-0000-0000-0000-000000000000/resourcegroups/test-resource-group/providers/microsoft.web/sites/site-name-test",
            ),
            (AAS_SITE_KIND, "app"),
            (AAS_SITE_NAME, "site-name-test"),
            (AAS_SITE_TYPE, "app"),
            (AAS_SUBSCRIPTION_ID, "00000000-0000-0000-0000-000000000000"),
        ]);
        // Go reads the absent function runtime as "", so the Agent's test checks for "". Only these ten keys exist.
        assert_eq!(linux, expected);

        assert_eq!(tag(&function_app, AAS_FUNCTION_RUNTIME), Some("~4"));
        assert_eq!(tag(&function_app, AAS_RUNTIME), Some("node"));
        assert_eq!(tag(&function_app, AAS_SITE_KIND), Some("functionapp"));
        assert_eq!(function_app.len(), 11);
    }

    // Ported from the trace-agent's `TestInECSManagedInstancesSidecar`, with the cases that give no origin. See
    // https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/config/config_test.go#L175-L181.
    #[test]
    fn ecs_managed_instances_sidecar_needs_both_variables_exactly() {
        let sidecar = tags_for(
            &[
                ("DD_ECS_DEPLOYMENT_MODE", "sidecar"),
                ("AWS_EXECUTION_ENV", "AWS_ECS_MANAGED_INSTANCES"),
            ],
            "linux",
        );
        assert_eq!(sidecar, owned([(ORIGIN_KEY, ECS_MANAGED_INSTANCES_ORIGIN)]));

        let no_origin: [EnvVars<'_>; 5] = [
            &[
                ("DD_ECS_DEPLOYMENT_MODE", "SIDECAR"),
                ("AWS_EXECUTION_ENV", "AWS_ECS_MANAGED_INSTANCES"),
            ],
            &[
                ("DD_ECS_DEPLOYMENT_MODE", "daemon"),
                ("AWS_EXECUTION_ENV", "AWS_ECS_MANAGED_INSTANCES"),
            ],
            &[("DD_ECS_DEPLOYMENT_MODE", "sidecar")],
            &[
                ("DD_ECS_DEPLOYMENT_MODE", "sidecar"),
                ("AWS_EXECUTION_ENV", "AWS_ECS_FARGATE"),
            ],
            &[],
        ];
        for vars in no_origin {
            assert_eq!(tags_for(vars, "linux"), BTreeMap::new(), "{vars:?}");
        }
    }

    #[test]
    fn azure_app_service_is_detected_by_either_variable_even_when_empty() {
        for var in ["WEBSITE_STACK", "WEBSITE_APPSERVICEAPPLOGS_TRACE_ENABLED"] {
            for value in ["", "x"] {
                let tags = tags_for(&[(var, value)], "linux");
                assert_eq!(tag(&tags, AAS_SITE_TYPE), Some("app"), "{var}={value:?}");
            }
        }
    }

    #[test]
    fn azure_app_service_takes_precedence_over_an_ecs_sidecar() {
        let tags = tags_for(
            &[
                ("WEBSITE_STACK", "NODE"),
                ("DD_ECS_DEPLOYMENT_MODE", "sidecar"),
                ("AWS_EXECUTION_ENV", "AWS_ECS_MANAGED_INSTANCES"),
            ],
            "linux",
        );
        assert_eq!(tag(&tags, ORIGIN_KEY), None);
        assert_eq!(tag(&tags, AAS_RUNTIME), Some("Node.js"));
    }

    #[test]
    fn unset_variables_give_unknown_or_empty_values() {
        let tags = tags_for(&[("WEBSITE_STACK", "")], "linux");
        let expected = owned([
            (AAS_INSTANCE_ID, "unknown"),
            (AAS_INSTANCE_NAME, "unknown"),
            (AAS_OPERATING_SYSTEM, "linux"),
            (AAS_RUNTIME, "unknown"),
            (AAS_RESOURCE_GROUP, ""),
            (AAS_RESOURCE_ID, ""),
            (AAS_SITE_KIND, "app"),
            (AAS_SITE_NAME, ""),
            (AAS_SITE_TYPE, "app"),
            (AAS_SUBSCRIPTION_ID, ""),
        ]);
        assert_eq!(tags, expected);

        // A variable that is set to an empty value isn't unknown.
        let tags = tags_for(
            &[("WEBSITE_STACK", ""), ("WEBSITE_INSTANCE_ID", ""), ("COMPUTERNAME", "")],
            "linux",
        );
        assert_eq!(tag(&tags, AAS_INSTANCE_ID), Some(""));
        assert_eq!(tag(&tags, AAS_INSTANCE_NAME), Some(""));
    }

    #[test]
    fn subscription_and_resource_ids() {
        let base = [
            ("WEBSITE_STACK", "NODE"),
            ("WEBSITE_SITE_NAME", "My-Site"),
            ("WEBSITE_RESOURCE_GROUP", "My-RG"),
        ];

        // The resource ID keeps the case of its parts.
        let mut vars = base.to_vec();
        vars.push(("WEBSITE_OWNER_NAME", "ABC+def+ghi"));
        let tags = tags_for(&vars, "linux");
        assert_eq!(tag(&tags, AAS_SUBSCRIPTION_ID), Some("ABC"));
        assert_eq!(
            tag(&tags, AAS_RESOURCE_ID),
            Some("/subscriptions/ABC/resourcegroups/My-RG/providers/microsoft.web/sites/My-Site")
        );

        // An owner name without `+` has no subscription ID, so the resource ID is empty too.
        let mut vars = base.to_vec();
        vars.push(("WEBSITE_OWNER_NAME", "ABC"));
        let tags = tags_for(&vars, "linux");
        assert_eq!(tag(&tags, AAS_SUBSCRIPTION_ID), Some(""));
        assert_eq!(tag(&tags, AAS_RESOURCE_ID), Some(""));
    }

    // Extends the trace-agent's `TestGetLinuxRuntime` and `TestGetWindowsRuntime`. See
    // https://github.com/DataDog/datadog-agent/blob/8c16757707054a5c6611510798a0588aba1b6723/pkg/trace/traceutil/azure_test.go#L55-L104.
    #[test]
    fn runtime_follows_the_operating_system_and_stack() {
        let cases: [(&str, EnvVars<'_>, &str); 18] = [
            ("linux", &[("WEBSITE_STACK", "DOCKER")], "Container"),
            (
                "linux",
                &[("WEBSITE_STACK", ""), ("DOCKER_SERVER_VERSION", "19.03.15+azure")],
                "Container",
            ),
            ("linux", &[("WEBSITE_STACK", "")], "unknown"),
            ("linux", &[("WEBSITE_STACK", "JAVA")], "Java"),
            ("linux", &[("WEBSITE_STACK", "TOMCAT")], "Java"),
            ("linux", &[("WEBSITE_STACK", "NODE")], "Node.js"),
            ("linux", &[("WEBSITE_STACK", "PYTHON")], "Python"),
            ("linux", &[("WEBSITE_STACK", "DOTNETCORE")], ".NET"),
            ("linux", &[("WEBSITE_STACK", "PHP")], "PHP"),
            ("linux", &[("WEBSITE_STACK", "node")], "unknown"),
            ("darwin", &[("WEBSITE_STACK", "PYTHON")], "Python"),
            ("aix", &[("WEBSITE_STACK", "PHP")], "PHP"),
            ("windows", &[("WEBSITE_STACK", "JAVA")], "Java"),
            (
                "windows",
                &[("WEBSITE_STACK", "NODE"), ("WEBSITE_NODE_DEFAULT_VERSION", "18")],
                "Node.js",
            ),
            ("windows", &[("WEBSITE_STACK", "PHP")], ".NET"),
            ("windows", &[("WEBSITE_STACK", "")], ".NET"),
            (
                "windows",
                &[("WEBSITE_APPSERVICEAPPLOGS_TRACE_ENABLED", "true")],
                ".NET",
            ),
            ("freebsd", &[("WEBSITE_STACK", "NODE")], "unknown"),
        ];
        for (goos, vars, expected) in cases {
            let tags = tags_for(vars, goos);
            assert_eq!(tag(&tags, AAS_RUNTIME), Some(expected), "{goos} {vars:?}");
            assert_eq!(tag(&tags, AAS_OPERATING_SYSTEM), Some(goos));
        }
    }

    #[test]
    fn extension_version_is_the_first_non_empty_variable_on_windows_only() {
        let cases: [(EnvVars<'_>, Option<&str>); 5] = [
            (
                &[
                    ("DD_AAS_EXTENSION_VERSION", "1"),
                    ("DD_AAS_JAVA_EXTENSION_VERSION", "2"),
                    ("DD_AAS_DOTNET_EXTENSION_VERSION", "3"),
                ],
                Some("1"),
            ),
            (
                &[
                    ("DD_AAS_EXTENSION_VERSION", ""),
                    ("DD_AAS_JAVA_EXTENSION_VERSION", "2"),
                    ("DD_AAS_DOTNET_EXTENSION_VERSION", "3"),
                ],
                Some("2"),
            ),
            (&[("DD_AAS_DOTNET_EXTENSION_VERSION", "3")], Some("3")),
            (&[("DD_AAS_EXTENSION_VERSION", "")], None),
            (&[], None),
        ];
        for (vars, expected) in cases {
            let mut vars = vars.to_vec();
            vars.push(("WEBSITE_STACK", ""));
            assert_eq!(
                tag(&tags_for(&vars, "windows"), AAS_EXTENSION_VERSION),
                expected,
                "{vars:?}"
            );
        }

        let tags = tags_for(&[("WEBSITE_STACK", ""), ("DD_AAS_EXTENSION_VERSION", "1")], "linux");
        assert_eq!(tag(&tags, AAS_EXTENSION_VERSION), None);
    }

    #[test]
    fn empty_function_worker_runtime_still_makes_a_function_app() {
        let tags = tags_for(&[("WEBSITE_STACK", "NODE"), ("FUNCTIONS_WORKER_RUNTIME", "")], "linux");
        assert_eq!(tag(&tags, AAS_RUNTIME), Some(""));
        assert_eq!(tag(&tags, AAS_FUNCTION_RUNTIME), Some(""));
        assert_eq!(tag(&tags, AAS_SITE_KIND), Some("functionapp"));
    }
}
