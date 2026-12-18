use agent_data_plane_config::shared::{self, EcsDeploymentMode};
use datadog_agent_runtime::env::ResolvedEnvironmentProvider;
use saluki_env::features::{Feature, FeatureDetector};
use tracing::{info, warn};

/// Returns the provider when the Datadog Agent serves its resolved environment, or `None` when ADP uses its own
/// discovery: in standalone mode, or under a Datadog Agent that doesn't implement `GetResolvedEnvironment`.
///
/// The second case exists only for the development skew between saluki `main` and the pinned Datadog Agent nightly.
/// Remove it once the pinned Datadog Agent serves `GetResolvedEnvironment`.
fn agent_resolved(resolved: Option<&ResolvedEnvironmentProvider>) -> Option<&ResolvedEnvironmentProvider> {
    resolved.filter(|resolved| !resolved.is_unsupported())
}

/// Returns the static tags to attach to the telemetry that DogStatsD and OTLP receive.
///
/// `resolved` is the environment that the Datadog Agent resolved, or `None` in standalone mode. Under the Datadog Agent,
/// the tags are the Agent's static tags, as-is, so that they match what the Agent attaches. In standalone mode, or under
/// a Datadog Agent that doesn't serve its resolved environment, they're built from the configuration with
/// [`resolve_static_tags`].
///
/// Like the Datadog Agent, callers compute the static tags once at startup. A value that the Datadog Agent resolves later,
/// such as a Kubernetes cluster ID, doesn't change them.
pub(crate) fn static_tags(
    resolved: Option<&ResolvedEnvironmentProvider>, static_tags: &shared::StaticTagSettings,
    global_tags: &shared::GlobalTags, features: &FeatureDetector,
) -> Vec<String> {
    match agent_resolved(resolved) {
        Some(resolved) => match resolved.current() {
            Some(env) => env.static_tags().to_vec(),
            None => {
                // Callers get the hostname first, which fails in this case, so this shouldn't happen.
                warn!("The Datadog Agent's resolved environment isn't available. Attaching no static tags.");
                Vec::new()
            }
        },
        None => resolve_static_tags(static_tags, global_tags, EcsEnvironment::from_features(features)),
    }
}

/// Returns `true` if the deployment runs on EKS Fargate.
///
/// Under the Datadog Agent, this is whether the Agent detected EKS Fargate. In standalone mode, or under a Datadog Agent
/// that doesn't serve its resolved environment, it's the `eks_fargate` setting.
pub(crate) fn is_eks_fargate(
    resolved: Option<&ResolvedEnvironmentProvider>, static_tags: &shared::StaticTagSettings,
) -> bool {
    match agent_resolved(resolved) {
        Some(resolved) => resolved.current().is_some_and(|env| env.is_eks_fargate()),
        None => static_tags.eks_fargate,
    }
}

/// The Amazon ECS environment that the process runs in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EcsEnvironment {
    /// Neither ECS Fargate nor ECS Managed Instances.
    Other,

    /// ECS Fargate, where the Agent always runs as a sidecar.
    Fargate,

    /// ECS Managed Instances, where the Agent runs as a sidecar only when `ecs_deployment_mode` is `sidecar`.
    ManagedInstances,
}

impl EcsEnvironment {
    /// Returns the environment that the detector found.
    pub(crate) fn from_features(features: &FeatureDetector) -> Self {
        if features.is_feature_available(Feature::EcsFargate) {
            Self::Fargate
        } else if features.is_feature_available(Feature::EcsManagedInstances) {
            Self::ManagedInstances
        } else {
            Self::Other
        }
    }

    fn is_sidecar(self, deployment_mode: EcsDeploymentMode) -> bool {
        match self {
            Self::Other => false,
            Self::Fargate => true,
            Self::ManagedInstances => deployment_mode == EcsDeploymentMode::Sidecar,
        }
    }
}

/// Resolves tags which must be attached directly to sidecar telemetry, in standalone mode.
///
/// These tags are necessary because sidecars do not have host tags for the backend to associate with their telemetry.
/// This follows `GetStaticTagsSlice` in the Datadog Agent, except that it never adds `orch_cluster_id`, which needs the
/// Cluster Agent.
fn resolve_static_tags(
    static_tags: &shared::StaticTagSettings, global_tags: &shared::GlobalTags, ecs: EcsEnvironment,
) -> Vec<String> {
    let mut tags = Vec::new();

    if !static_tags.provider_kind.is_empty() {
        tags.push(format!("provider_kind:{}", static_tags.provider_kind));
    }

    if !ecs.is_sidecar(static_tags.ecs_deployment_mode) && !static_tags.eks_fargate {
        return tags;
    }

    tags.extend(global_tags.tags.iter().cloned());
    tags.extend(global_tags.extra_tags.iter().cloned());

    if !static_tags.eks_fargate {
        return tags;
    }

    if !static_tags.kubernetes_kubelet_nodename.is_empty() {
        tags.push(format!("eks_fargate_node:{}", static_tags.kubernetes_kubelet_nodename));
    } else {
        info!(
            "Tag 'eks_fargate_node' will be missing from Fargate telemetry due to missing configuration data. Set \
             'kubernetes_kubelet_nodename' in the Agent configuration."
        );
    }

    if !tags.iter().any(|tag| tag.starts_with("kube_cluster_name:")) {
        if static_tags.cluster_name.is_empty() {
            info!("Couldn't build the 'kube_cluster_name' tag: cluster_name is not configured.");
        } else if let Some(cluster_name) = static_tags.kube_cluster_name() {
            tags.push(format!("kube_cluster_name:{cluster_name}"));
        } else {
            warn!(
                cluster_name = static_tags.cluster_name,
                "Couldn't build the 'kube_cluster_name' tag: cluster_name isn't a valid cluster name. Use lowercase \
                 letters, digits, '-', '_' and '.', start and end each '.'-separated label with a letter or a digit, \
                 and use at most 254 bytes."
            );
        }
    }

    tags.push("kube_distribution:eks".to_string());
    tags
}

#[cfg(test)]
mod tests {
    use agent_data_plane_config::shared::{self, EcsDeploymentMode};
    use datadog_agent_runtime::env::{ResolvedEnvironment, ResolvedEnvironmentProvider};
    use datadog_protos::agent as proto;
    use saluki_env::features::{Feature, FeatureDetector};

    use super::{is_eks_fargate, resolve_static_tags, static_tags, EcsEnvironment};

    fn agent(detected_features: &[&str], tags: &[&str]) -> ResolvedEnvironmentProvider {
        ResolvedEnvironmentProvider::fixed(Some(ResolvedEnvironment::from(proto::ResolvedEnvironment {
            deployment: Some(proto::DeploymentEnvironment {
                detected_features: detected_features.iter().map(|name| name.to_string()).collect(),
                is_sidecar: Some(true),
            }),
            static_tags: tags.iter().map(|tag| tag.to_string()).collect(),
            ..Default::default()
        })))
    }

    #[test]
    fn under_the_agent_the_agent_static_tags_are_used_as_is() {
        // The configuration would make the builder add EKS Fargate tags, but the Agent's list wins.
        let resolved = agent(
            &["eksfargate", "kubernetes"],
            &[
                "env:prod",
                "eks_fargate_node:node-b",
                "orch_cluster_id:abc",
                "kube_distribution:eks",
            ],
        );
        let features = FeatureDetector::from_detected_features(Feature::none());

        let tags = static_tags(
            Some(&resolved),
            &eks_fargate_static_tags("configured-cluster"),
            &global_tags(),
            &features,
        );

        assert_eq!(
            tags,
            [
                "env:prod",
                "eks_fargate_node:node-b",
                "orch_cluster_id:abc",
                "kube_distribution:eks"
            ]
        );
    }

    #[test]
    fn under_the_agent_without_a_resolved_environment_there_are_no_static_tags() {
        let resolved = ResolvedEnvironmentProvider::fixed(None);
        let features = FeatureDetector::from_detected_features(Feature::EcsFargate);

        let tags = static_tags(
            Some(&resolved),
            &shared::StaticTagSettings::default(),
            &global_tags(),
            &features,
        );

        assert!(tags.is_empty());
    }

    #[test]
    fn an_agent_without_the_resolved_environment_falls_back_to_the_builder() {
        let unsupported = ResolvedEnvironmentProvider::unsupported();
        let features = FeatureDetector::from_detected_features(Feature::EcsFargate);

        let tags = static_tags(
            Some(&unsupported),
            &shared::StaticTagSettings::default(),
            &global_tags(),
            &features,
        );

        assert_eq!(tags, ["env:prod", "team:metrics"]);
        assert!(is_eks_fargate(Some(&unsupported), &eks_fargate_static_tags("prod")));
        assert!(!is_eks_fargate(
            Some(&unsupported),
            &shared::StaticTagSettings::default()
        ));
    }

    #[test]
    fn standalone_builds_the_static_tags_from_the_configuration() {
        let features = FeatureDetector::from_detected_features(Feature::EcsFargate);

        let tags = static_tags(None, &shared::StaticTagSettings::default(), &global_tags(), &features);

        assert_eq!(tags, ["env:prod", "team:metrics"]);
    }

    #[test]
    fn eks_fargate_comes_from_the_agent_or_the_configuration() {
        let configured = eks_fargate_static_tags("prod");
        let not_configured = shared::StaticTagSettings::default();

        assert!(is_eks_fargate(Some(&agent(&["eksfargate"], &[])), &not_configured));
        assert!(!is_eks_fargate(Some(&agent(&["kubernetes"], &[])), &configured));
        assert!(!is_eks_fargate(
            Some(&ResolvedEnvironmentProvider::fixed(None)),
            &configured
        ));
        assert!(is_eks_fargate(None, &configured));
        assert!(!is_eks_fargate(None, &not_configured));
    }

    fn global_tags() -> shared::GlobalTags {
        shared::GlobalTags {
            tags: vec!["env:prod".to_string()],
            extra_tags: vec!["team:metrics".to_string()],
            ..Default::default()
        }
    }

    fn eks_fargate_static_tags(cluster_name: &str) -> shared::StaticTagSettings {
        shared::StaticTagSettings {
            eks_fargate: true,
            kubernetes_kubelet_nodename: "node-a".to_string(),
            cluster_name: cluster_name.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn ecs_environment_comes_from_the_detected_features() {
        let cases = [
            (Feature::none(), EcsEnvironment::Other),
            (Feature::Kubernetes, EcsEnvironment::Other),
            (Feature::EcsFargate, EcsEnvironment::Fargate),
            (Feature::EcsManagedInstances, EcsEnvironment::ManagedInstances),
        ];

        for (detected, expected) in cases {
            let features = FeatureDetector::from_detected_features(detected);
            assert_eq!(EcsEnvironment::from_features(&features), expected, "{detected:?}");
        }
    }

    #[test]
    fn static_metric_tags_match_provider_and_eks_fargate_order() {
        let static_tags = shared::StaticTagSettings {
            provider_kind: "autopilot".to_string(),
            ..eks_fargate_static_tags("configured-cluster")
        };
        let global_tags = shared::GlobalTags {
            tags: vec!["kube_cluster_name:manual-cluster".to_string(), "env:prod".to_string()],
            extra_tags: vec!["team:metrics".to_string()],
            ..Default::default()
        };

        let tags = resolve_static_tags(&static_tags, &global_tags, EcsEnvironment::Other);

        assert_eq!(
            tags,
            [
                "provider_kind:autopilot",
                "kube_cluster_name:manual-cluster",
                "env:prod",
                "team:metrics",
                "eks_fargate_node:node-a",
                "kube_distribution:eks",
            ]
        );
    }

    #[test]
    fn ecs_fargate_static_tags_include_global_tags() {
        for deployment_mode in [
            EcsDeploymentMode::Auto,
            EcsDeploymentMode::Daemon,
            EcsDeploymentMode::Sidecar,
        ] {
            let static_tags = shared::StaticTagSettings {
                ecs_deployment_mode: deployment_mode,
                ..Default::default()
            };

            let tags = resolve_static_tags(&static_tags, &global_tags(), EcsEnvironment::Fargate);

            assert_eq!(tags, ["env:prod", "team:metrics"], "{deployment_mode:?}");
        }
    }

    #[test]
    fn ecs_managed_instances_static_tags_include_global_tags_only_in_a_sidecar() {
        for (deployment_mode, expected) in [
            (EcsDeploymentMode::Auto, &[][..]),
            (EcsDeploymentMode::Daemon, &[][..]),
            (EcsDeploymentMode::Sidecar, &["env:prod", "team:metrics"][..]),
        ] {
            let static_tags = shared::StaticTagSettings {
                ecs_deployment_mode: deployment_mode,
                ..Default::default()
            };

            let tags = resolve_static_tags(&static_tags, &global_tags(), EcsEnvironment::ManagedInstances);

            assert_eq!(tags, expected, "{deployment_mode:?}");
        }
    }

    #[test]
    fn a_sidecar_mode_outside_ecs_adds_no_global_tags() {
        let static_tags = shared::StaticTagSettings {
            ecs_deployment_mode: EcsDeploymentMode::Sidecar,
            ..Default::default()
        };

        assert!(resolve_static_tags(&static_tags, &global_tags(), EcsEnvironment::Other).is_empty());
    }

    #[test]
    fn eks_fargate_cluster_name_tag_complies_with_rfc_1123() {
        for (cluster_name, expected) in [
            ("prod", "kube_cluster_name:prod"),
            ("otlpaws_prod", "kube_cluster_name:otlpaws-prod"),
            ("us_east.prod-1", "kube_cluster_name:us-east.prod-1"),
        ] {
            let tags = resolve_static_tags(
                &eks_fargate_static_tags(cluster_name),
                &shared::GlobalTags::default(),
                EcsEnvironment::Other,
            );

            assert_eq!(
                tags,
                ["eks_fargate_node:node-a", expected, "kube_distribution:eks"],
                "{cluster_name}"
            );
        }
    }

    #[test]
    fn eks_fargate_invalid_cluster_name_adds_no_cluster_name_tag() {
        let too_long = "a".repeat(255);
        for cluster_name in [
            "Prod",
            "-prod",
            "prod_",
            "prod.",
            ".prod",
            "prod..eu",
            "prod cluster",
            too_long.as_str(),
        ] {
            let tags = resolve_static_tags(
                &eks_fargate_static_tags(cluster_name),
                &shared::GlobalTags::default(),
                EcsEnvironment::Other,
            );

            assert_eq!(
                tags,
                ["eks_fargate_node:node-a", "kube_distribution:eks"],
                "{cluster_name}"
            );
        }

        let longest = "a".repeat(254);
        let tags = resolve_static_tags(
            &eks_fargate_static_tags(&longest),
            &shared::GlobalTags::default(),
            EcsEnvironment::Other,
        );
        assert_eq!(tags[1], format!("kube_cluster_name:{longest}"));
    }
}
