use agent_data_plane_config::shared::{self, EcsDeploymentMode};
use saluki_env::features::{Feature, FeatureDetector};
use tracing::{info, warn};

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

/// Resolves tags which must be attached directly to sidecar telemetry.
///
/// These tags are necessary because sidecars do not have host tags for the backend to associate with their telemetry.
pub(crate) fn resolve_static_tags(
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
    use saluki_env::features::{Feature, FeatureDetector};

    use super::{resolve_static_tags, EcsEnvironment};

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
