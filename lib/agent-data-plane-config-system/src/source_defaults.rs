//! Environment-dependent defaults set before local inputs, with default provenance.

use std::path::Path;

use agent_data_plane_config::Provenance;
use serde_json::json;

use crate::source::SourceTree;

/// Mirrors the Agent's setup/fixup_init.go container and Kubernetes defaults. Use the captured
/// environment, not the process environment, so loading and replay see the same inputs.
pub(crate) fn environment_defaults(vars: &[(String, String)]) -> SourceTree {
    defaults_with(
        |key| vars.iter().any(|(name, value)| name == key && !value.is_empty()),
        // Like the Agent's !os.IsNotExist(err), an inaccessible path still counts as present.
        |path| Path::new(path).try_exists().unwrap_or(true),
    )
}

fn defaults_with(is_present: impl Fn(&str) -> bool, exists: impl Fn(&str) -> bool) -> SourceTree {
    let container = is_present("DOCKER_DD_AGENT");
    let proc_root = if container && exists("/host/proc") {
        "/host/proc"
    } else {
        "/proc"
    };
    let cgroup_root = if container && exists("/host/sys/fs/cgroup/") {
        "/host/sys/fs/cgroup/"
    } else if !container && exists("/cgroup/memory/memory.stat") {
        "/cgroup/"
    } else {
        "/sys/fs/cgroup/"
    };
    let mut defaults = SourceTree::empty();
    defaults.insert("container_proc_root", json!(proc_root), Provenance::Default);
    defaults.insert("container_cgroup_root", json!(cgroup_root), Provenance::Default);
    if is_present("KUBERNETES") || is_present("KUBERNETES_SERVICE_PORT") || is_present("DD_EKS_FARGATE") {
        defaults.insert("apm_config.apm_non_local_traffic", json!(true), Provenance::Default);
    }
    defaults
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_docker_and_kubernetes_defaults_follow_environment_and_mounts() {
        for (vars, mounts, proc_root, cgroup_root, non_local) in [
            (vec![], vec![], "/proc", "/sys/fs/cgroup/", false),
            (vec![], vec!["/cgroup/memory/memory.stat"], "/proc", "/cgroup/", false),
            (vec!["DOCKER_DD_AGENT"], vec![], "/proc", "/sys/fs/cgroup/", false),
            (
                vec!["DOCKER_DD_AGENT"],
                vec!["/host/proc", "/host/sys/fs/cgroup/"],
                "/host/proc",
                "/host/sys/fs/cgroup/",
                false,
            ),
            (vec!["KUBERNETES"], vec![], "/proc", "/sys/fs/cgroup/", true),
            (
                vec!["KUBERNETES_SERVICE_PORT"],
                vec![],
                "/proc",
                "/sys/fs/cgroup/",
                true,
            ),
            (vec!["DD_EKS_FARGATE"], vec![], "/proc", "/sys/fs/cgroup/", true),
        ] {
            let mut defaults = defaults_with(|key| vars.contains(&key), |path| mounts.contains(&path));
            assert_eq!(
                defaults.remove("container_proc_root"),
                Some((json!(proc_root), Provenance::Default))
            );
            assert_eq!(
                defaults.remove("container_cgroup_root"),
                Some((json!(cgroup_root), Provenance::Default))
            );
            assert_eq!(
                defaults.remove("apm_config.apm_non_local_traffic"),
                non_local.then_some((json!(true), Provenance::Default))
            );
        }
    }

    #[test]
    fn empty_environment_markers_do_not_enable_defaults() {
        let mut defaults = environment_defaults(&[
            ("KUBERNETES".into(), "".into()),
            ("KUBERNETES_SERVICE_PORT".into(), "".into()),
            ("DD_EKS_FARGATE".into(), "".into()),
            ("DOCKER_DD_AGENT".into(), "".into()),
        ]);
        assert_eq!(
            defaults.remove("container_proc_root"),
            Some((json!("/proc"), Provenance::Default))
        );
        assert_eq!(defaults.value("apm_config.apm_non_local_traffic"), None);
    }

    #[test]
    fn local_file_and_environment_override_defaults_before_translation() {
        use datadog_agent_config::datadog_renamed_keys;

        use crate::loaded::{read_local, EnvPrecedence};

        let vars = [
            ("DOCKER_DD_AGENT".into(), "yes".into()),
            ("KUBERNETES".into(), "yes".into()),
            ("DD_CONTAINER_PROC_ROOT".into(), "/env/proc".into()),
            ("DD_APM_NON_LOCAL_TRAFFIC".into(), "false".into()),
        ];
        for precedence in [EnvPrecedence::BeforeFile, EnvPrecedence::AfterFile] {
            let mut reading = read_local(
                "container_proc_root: /file/proc\ncontainer_cgroup_root: /file/cgroup\napm_config:\n  apm_non_local_traffic: false\n",
                Path::new("defaults.yaml"),
                &vars,
                precedence,
                datadog_renamed_keys(),
            ).unwrap();
            assert!(reading.local.is_ok());
            let proc_root = if matches!(precedence, EnvPrecedence::AfterFile) {
                "/env/proc"
            } else {
                "/file/proc"
            };
            for (key, value) in [
                ("container_proc_root", json!(proc_root)),
                ("container_cgroup_root", json!("/file/cgroup")),
                ("apm_config.apm_non_local_traffic", json!(false)),
            ] {
                assert_eq!(reading.base.remove(key), Some((value, Provenance::Explicit)));
            }
        }
    }

    #[test]
    fn explicit_values_win_and_keep_their_provenance() {
        let defaults = defaults_with(|_| true, |_| true);
        let explicit = SourceTree::all_explicit(json!({
            "container_proc_root": "",
            "container_cgroup_root": "custom/cgroup",
            "apm_config": { "apm_non_local_traffic": false }
        }));
        let values = [
            ("container_proc_root", json!("")),
            ("container_cgroup_root", json!("custom/cgroup")),
            ("apm_config.apm_non_local_traffic", json!(false)),
        ];
        let streamed = SourceTree::from_settings(
            &values
                .iter()
                .map(|(key, value)| {
                    saluki_config::dynamic::ConfigSetting::new(
                        *key,
                        value.clone(),
                        saluki_config::dynamic::Provenance::Explicit,
                    )
                })
                .collect::<Vec<_>>(),
        );
        for explicit in [explicit, streamed] {
            let mut merged = defaults.overlay(&explicit);
            for (key, value) in &values {
                assert_eq!(merged.remove(key), Some((value.clone(), Provenance::Explicit)));
            }
        }
    }
}
