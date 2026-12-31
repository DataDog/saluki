//! Platform- and environment-dependent defaults set before local inputs, with default provenance.

use std::path::Path;

use agent_data_plane_config::Provenance;
use datadog_agent_commons::platform::PlatformSettings;
use datadog_agent_config::DatadogConfiguration;
use serde_json::json;

use crate::source::SourceTree;

/// Mirrors the Agent's path, container, and Kubernetes defaults. Use the captured environment,
/// not the process environment, so loading and replay see the same inputs.
pub(crate) fn local_defaults(vars: &[(String, String)]) -> SourceTree {
    path_defaults().overlay(&defaults_with(
        |key| vars.iter().any(|(name, value)| name == key && !value.is_empty()),
        // Like the Agent's !os.IsNotExist(err), an inaccessible path still counts as present.
        |path| Path::new(path).try_exists().unwrap_or(true),
    ))
}

/// Resolves only schema defaults, before an explicit file, environment, or stream value is overlaid.
///
/// This stays in the loading layer: the Datadog source model does not depend on platform services.
pub(crate) fn path_defaults() -> SourceTree {
    let schema = DatadogConfiguration::schema_defaults();
    let mut defaults = SourceTree::empty();
    for (key, value) in [
        ("run_path", &schema.run_path),
        ("forwarder_storage_path", &schema.forwarder_storage_path),
        ("data_plane.log_file", &schema.data_plane.log_file),
        ("dogstatsd_log_file", &schema.dogstatsd_log_file),
    ] {
        defaults.insert(key, json!(resolve_path(value)), Provenance::Default);
    }
    defaults
}

// The Agent resolves these paths during BuildSchema, before it merges user inputs.
// https://github.com/DataDog/datadog-agent/blob/de2ef441d3bf5748ea01a25f08fbd5245f686bfd/pkg/config/nodetreemodel/config.go#L780-L787
fn resolve_path(value: &str) -> String {
    let (root, suffix) = if let Some(suffix) = value.strip_prefix("${log_path}") {
        (PlatformSettings::get_log_dir_path(), suffix)
    } else if let Some(suffix) = value.strip_prefix("${run_path}") {
        (PlatformSettings::get_run_dir_path(), suffix)
    } else {
        return value.to_owned();
    };
    let mut path = root.to_path_buf();
    // Join each schema component so nested paths use native separators on Windows too.
    path.extend(suffix.split('/').filter(|component| !component.is_empty()));
    path.to_string_lossy().into_owned()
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
    // The Agent checks non-empty environment markers here, not the parsed `eks_fargate` setting.
    // https://github.com/DataDog/datadog-agent/blob/de2ef441d3bf5748ea01a25f08fbd5245f686bfd/pkg/config/setup/fixup_init.go#L65-L91
    if is_present("KUBERNETES") || is_present("KUBERNETES_SERVICE_PORT") || is_present("DD_EKS_FARGATE") {
        defaults.insert("apm_config.apm_non_local_traffic", json!(true), Provenance::Default);
    }
    defaults
}

#[cfg(test)]
mod tests {
    use saluki_config::dynamic::{ConfigSetting, Provenance as StreamProvenance};

    use super::*;

    #[test]
    fn source_defaults_resolve_paths_for_the_host_platform() {
        use crate::loaded::{read_local, EnvPrecedence};

        let reading = read_local(
            "{}",
            Path::new("defaults.yaml"),
            &[],
            EnvPrecedence::AfterFile,
            datadog_agent_config::datadog_renamed_keys(),
        )
        .unwrap();
        let config: DatadogConfiguration = serde_json::from_value(reading.base.to_value()).unwrap();
        assert_eq!(config.run_path, PlatformSettings::get_run_dir_path().to_string_lossy());
        assert_eq!(
            config.forwarder_storage_path,
            PlatformSettings::get_run_dir_path()
                .join("transactions_to_retry")
                .to_string_lossy()
        );
        assert_eq!(
            config.data_plane.log_file,
            PlatformSettings::get_default_log_file_path().to_string_lossy()
        );
        assert_eq!(
            config.dogstatsd_log_file,
            PlatformSettings::get_default_dogstatsd_log_file_path().to_string_lossy()
        );
        assert_eq!(
            reading.local.unwrap().shared.run_path.as_deref(),
            Some(PlatformSettings::get_run_dir_path())
        );
        for (key, _, provenance) in reading.base.flattened_keys() {
            assert_eq!(provenance, Provenance::Default, "{key}");
        }
    }

    #[test]
    fn an_explicit_run_path_does_not_rebase_the_agent_storage_default() {
        use crate::loaded::{read_local, EnvPrecedence};

        let reading = read_local(
            "run_path: custom/run",
            Path::new("defaults.yaml"),
            &[],
            EnvPrecedence::AfterFile,
            datadog_agent_config::datadog_renamed_keys(),
        )
        .unwrap();
        let storage_path = PlatformSettings::get_run_dir_path().join("transactions_to_retry");
        assert_eq!(reading.base.value("run_path"), Some(&json!("custom/run")));
        assert_eq!(reading.base.provenance("run_path"), Provenance::Explicit);
        assert_eq!(
            reading.base.value("forwarder_storage_path"),
            Some(&json!(storage_path.to_string_lossy()))
        );
        assert_eq!(reading.base.provenance("forwarder_storage_path"), Provenance::Default);
        let config = reading.local.unwrap();
        assert_eq!(config.shared.run_path.as_deref(), Some(Path::new("custom/run")));
        assert_eq!(config.shared.endpoints.forwarder.storage_path, storage_path);
    }

    #[test]
    fn explicit_paths_are_not_expanded() {
        use crate::loaded::{read_local, EnvPrecedence};

        let reading = read_local(
            r#"
run_path: ${run_path}
forwarder_storage_path: ${run_path}/custom
data_plane:
  log_file: ${log_path}/custom.log
dogstatsd_log_file: $HOME/dogstatsd.log
"#,
            Path::new("defaults.yaml"),
            &[],
            EnvPrecedence::AfterFile,
            datadog_agent_config::datadog_renamed_keys(),
        )
        .unwrap();
        let settings = [
            ("run_path", "${run_path}"),
            ("forwarder_storage_path", "${run_path}/custom"),
            ("data_plane.log_file", "${log_path}/custom.log"),
            ("dogstatsd_log_file", "$HOME/dogstatsd.log"),
        ];
        let vars: Vec<_> = settings
            .iter()
            .map(|(key, value)| {
                (
                    format!("DD_{}", key.to_uppercase().replace('.', "_")),
                    (*value).to_owned(),
                )
            })
            .collect();
        let environment = read_local(
            "{}",
            Path::new("defaults.yaml"),
            &vars,
            EnvPrecedence::AfterFile,
            datadog_agent_config::datadog_renamed_keys(),
        )
        .unwrap();
        let streamed = SourceTree::from_settings(
            &settings
                .iter()
                .map(|(key, value)| ConfigSetting::explicit(*key, json!(value)))
                .collect::<Vec<_>>(),
        );
        for sources in [reading.base, environment.base, path_defaults().overlay(&streamed)] {
            let config: DatadogConfiguration = serde_json::from_value(sources.to_value()).unwrap();
            assert_eq!(config.run_path, "${run_path}");
            assert_eq!(config.forwarder_storage_path, "${run_path}/custom");
            assert_eq!(config.data_plane.log_file, "${log_path}/custom.log");
            assert_eq!(config.dogstatsd_log_file, "$HOME/dogstatsd.log");
            for (key, _) in settings {
                assert_eq!(sources.provenance(key), Provenance::Explicit, "{key}");
            }
        }
    }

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
    fn eks_fargate_apm_default_uses_the_environment_marker_not_the_boolean_setting() {
        use crate::loaded::{read_local, EnvPrecedence};

        for (yaml, vars, non_local) in [
            ("eks_fargate: true", vec![], false),
            ("{}", vec![("DD_EKS_FARGATE".into(), "false".into())], true),
        ] {
            let reading = read_local(
                yaml,
                Path::new("defaults.yaml"),
                &vars,
                EnvPrecedence::AfterFile,
                datadog_agent_config::datadog_renamed_keys(),
            )
            .unwrap();
            let config: DatadogConfiguration = serde_json::from_value(reading.base.to_value()).unwrap();
            assert_eq!(config.apm_config.apm_non_local_traffic, non_local, "{yaml}: {vars:?}");
            if non_local {
                assert_eq!(
                    reading.base.provenance("apm_config.apm_non_local_traffic"),
                    Provenance::Default
                );
            }
        }
    }

    #[test]
    fn empty_environment_markers_do_not_enable_defaults() {
        let mut defaults = local_defaults(&[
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
                .map(|(key, value)| ConfigSetting::new(*key, value.clone(), StreamProvenance::Explicit))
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
