use std::path::PathBuf;

use tracing::info;

use super::{
    has_azure_app_services_extension, has_ecs_fargate, has_ecs_managed_instances, has_host_mapped_cgroupfs,
    has_host_mapped_procfs, has_kubernetes, has_legacy_cgroupfs_root, ContainerdDetector, Feature,
};

/// Detects workload features.
///
/// The feature detector is used to determine which features are present in the workload, such as if the application is
/// running in a Kubernetes environment or directly on Docker. This information is used to drive the collection of
/// workload metadata that powers entity tagging.
///
/// `FeatureDetector` can be used in an automatic detection mode, where it will attempt to detect all features that are
/// present, or it can be used to assert that a specific feature is present for scenarios where the feature is required,
/// and the workload is already known upfront.
#[derive(Clone)]
pub struct FeatureDetector {
    detected_features: Feature,
}

impl FeatureDetector {
    /// Creates a new `FeatureDetector` that checks for all possible features.
    ///
    /// If `containerd_socket_path` is given, that path is used for containerd detection. Otherwise, well-known paths
    /// are probed.
    pub fn automatic(containerd_socket_path: Option<PathBuf>) -> Self {
        Self::for_feature(containerd_socket_path, Feature::all_bits())
    }

    /// Creates a new `FeatureDetector` that checks for the given features.
    ///
    /// Multiple features can be checked for by combining the feature variants in a bitwise OR fashion.
    ///
    /// If `containerd_socket_path` is given, that path is used for containerd detection. Otherwise, well-known paths
    /// are probed.
    pub fn for_feature(containerd_socket_path: Option<PathBuf>, feature_mask: Feature) -> Self {
        let detected_features = Self::detect_features(containerd_socket_path, feature_mask);

        Self { detected_features }
    }

    /// Checks if the given feature was detected and is available.
    pub fn is_feature_available(&self, feature: Feature) -> bool {
        self.detected_features.contains(feature)
    }

    /// Replaces the detection result for the features in `mask` with `detected`.
    ///
    /// Use this when another source is authoritative for some features. Features outside `mask` keep their detection
    /// result, and features in `detected` outside `mask` are ignored.
    pub fn with_features_from(mut self, mask: Feature, detected: Feature) -> Self {
        self.detected_features = (self.detected_features & !mask) | (detected & mask);
        self
    }

    fn detect_features(containerd_socket_path: Option<PathBuf>, feature_mask: Feature) -> Feature {
        let mut detected_features = Feature::none();

        if feature_mask.contains(Feature::HostMappedProcfs) && has_host_mapped_procfs() {
            info!("Detected presence of host-mapped procfs.");
            detected_features |= Feature::HostMappedProcfs;
        }

        if feature_mask.contains(Feature::HostMappedCgroupfs) && has_host_mapped_cgroupfs() {
            info!("Detected presence of host-mapped cgroupfs.");
            detected_features |= Feature::HostMappedCgroupfs;
        }

        if feature_mask.contains(Feature::LegacyCgroupfsRoot) && has_legacy_cgroupfs_root() {
            info!("Detected presence of legacy cgroupfs root.");
            detected_features |= Feature::LegacyCgroupfsRoot;
        }

        if feature_mask.contains(Feature::Containerd)
            && ContainerdDetector::detect_grpc_socket_path(containerd_socket_path).is_some()
        {
            info!("Detected presence of containerd.");
            detected_features |= Feature::Containerd;
        }

        if feature_mask.contains(Feature::AzureAppServicesExtension) && has_azure_app_services_extension() {
            info!("Detected presence of the Azure App Services extension.");
            detected_features |= Feature::AzureAppServicesExtension;
        }

        if feature_mask.contains(Feature::EcsFargate) && has_ecs_fargate() {
            info!("Detected presence of Amazon ECS Fargate.");
            detected_features |= Feature::EcsFargate;
        }

        if feature_mask.contains(Feature::EcsManagedInstances) && has_ecs_managed_instances() {
            info!("Detected presence of Amazon ECS Managed Instances.");
            detected_features |= Feature::EcsManagedInstances;
        }

        if feature_mask.contains(Feature::Kubernetes) && has_kubernetes() {
            info!("Detected presence of Kubernetes.");
            detected_features |= Feature::Kubernetes;
        }

        detected_features
    }
}

#[cfg(any(test, feature = "test-util"))]
impl FeatureDetector {
    /// Creates a `FeatureDetector` that reports exactly the given features.
    ///
    /// Detection probes the real filesystem, so tests that need a specific set of features -- the host-mapped ones in
    /// particular, which depend on running inside a container -- can't reach them through the normal constructors
    /// without becoming dependent on the environment the tests run in.
    pub fn from_detected_features(detected_features: Feature) -> Self {
        Self { detected_features }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_features_from_replaces_only_the_masked_features() {
        let detector = FeatureDetector::from_detected_features(Feature::Containerd | Feature::EcsFargate)
            .with_features_from(
                Feature::EcsFargate | Feature::Kubernetes,
                Feature::Kubernetes | Feature::HostMappedProcfs,
            );

        assert!(detector.is_feature_available(Feature::Containerd));
        assert!(detector.is_feature_available(Feature::Kubernetes));
        assert!(!detector.is_feature_available(Feature::EcsFargate));
        assert!(!detector.is_feature_available(Feature::HostMappedProcfs));
    }
}
