//! Resolves path placeholders in schema defaults, never in explicit input values.

use datadog_agent_commons::platform::PlatformSettings;

// The Agent resolves these against defaultpaths during BuildSchema, before it merges user inputs.
// https://github.com/DataDog/datadog-agent/blob/de2ef441d3bf5748ea01a25f08fbd5245f686bfd/pkg/config/nodetreemodel/config.go#L780-L787
pub(crate) fn resolve(value: &str) -> String {
    let (root, suffix) = if let Some(suffix) = value.strip_prefix("${log_path}") {
        (PlatformSettings::get_log_dir_path(), suffix)
    } else if let Some(suffix) = value.strip_prefix("${run_path}") {
        (PlatformSettings::get_run_dir_path(), suffix)
    } else {
        return value.to_owned();
    };
    if suffix.is_empty() {
        root.to_string_lossy().into_owned()
    } else {
        root.join(suffix.trim_start_matches('/')).to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DatadogConfiguration;

    #[test]
    fn source_defaults_resolve_paths_for_the_host_platform() {
        let config = DatadogConfiguration::default();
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
        let empty: DatadogConfiguration = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(
            serde_json::to_value(empty).unwrap(),
            serde_json::to_value(config).unwrap()
        );
    }

    #[test]
    fn explicit_paths_are_not_expanded() {
        let input = serde_json::json!({
            "run_path": "${run_path}",
            "forwarder_storage_path": "${run_path}/custom",
            "data_plane": { "log_file": "${log_path}/custom.log" },
            "dogstatsd_log_file": "$HOME/dogstatsd.log"
        });
        let config: DatadogConfiguration = serde_json::from_value(input).unwrap();
        assert_eq!(config.run_path, "${run_path}");
        assert_eq!(config.forwarder_storage_path, "${run_path}/custom");
        assert_eq!(config.data_plane.log_file, "${log_path}/custom.log");
        assert_eq!(config.dogstatsd_log_file, "$HOME/dogstatsd.log");
    }
}
