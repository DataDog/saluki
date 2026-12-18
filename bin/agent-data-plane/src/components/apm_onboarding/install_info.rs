use std::{io::ErrorKind, path::Path};

use datadog_agent_commons::platform::PlatformSettings;
use datadog_agent_runtime::env;
use saluki_error::{ErrorContext as _, GenericError};
use serde::Deserialize;
use stringtheory::MetaString;

/// Installation information about the Datadog Agent.
#[derive(Debug, Deserialize, Eq, PartialEq)]
pub struct InstallInfo {
    pub install_id: MetaString,
    pub install_type: MetaString,
    pub install_time: u64,
}

impl InstallInfo {
    /// Converts the install signature that the Datadog Agent resolved.
    ///
    /// Like the trace-agent, this needs an install ID. A missing install type is empty, and a missing install time is
    /// `0`. Returns `None` if the install ID is missing or empty.
    pub fn from_agent(install: &env::InstallInfo) -> Option<Self> {
        let install_id = install.install_id.as_deref().filter(|id| !id.is_empty())?;
        Some(Self {
            install_id: install_id.into(),
            install_type: install.install_type.as_deref().unwrap_or_default().into(),
            install_time: install.install_time.unwrap_or_default(),
        })
    }

    /// Loads the installation info from `install.json` in the configuration directory, if the file exists.
    ///
    /// This never creates the file: under the Datadog Agent, the Agent owns it.
    ///
    /// # Errors
    ///
    /// If the file exists but can't be read or decoded, an error is returned.
    pub async fn load() -> Result<Option<Self>, GenericError> {
        Self::load_from(&PlatformSettings::get_config_dir_path().join("install.json")).await
    }

    async fn load_from(path: &Path) -> Result<Option<Self>, GenericError> {
        let data = match tokio::fs::read(path).await {
            Ok(data) => data,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e)
                    .with_error_context(|| format!("Failed to read installation info file '{}'.", path.display()))
            }
        };

        serde_json::from_slice(&data)
            .map(Some)
            .with_error_context(|| format!("Failed to decode installation info file '{}'.", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_install(id: Option<&str>, install_type: Option<&str>, time: Option<u64>) -> env::InstallInfo {
        env::InstallInfo {
            install_id: id.map(String::from),
            install_type: install_type.map(String::from),
            install_time: time,
        }
    }

    #[test]
    fn agent_install_info_is_used_as_is() {
        let info = InstallInfo::from_agent(&agent_install(Some("id-1"), Some("manual"), Some(42)));
        assert_eq!(
            info,
            Some(InstallInfo {
                install_id: "id-1".into(),
                install_type: "manual".into(),
                install_time: 42,
            })
        );
    }

    #[test]
    fn agent_install_info_defaults_missing_type_and_time_like_the_trace_agent() {
        let info = InstallInfo::from_agent(&agent_install(Some("id-1"), None, None));
        assert_eq!(
            info,
            Some(InstallInfo {
                install_id: "id-1".into(),
                install_type: "".into(),
                install_time: 0,
            })
        );
    }

    #[test]
    fn agent_install_info_without_an_install_id_is_ignored() {
        assert_eq!(
            InstallInfo::from_agent(&agent_install(None, Some("manual"), Some(42))),
            None
        );
        assert_eq!(
            InstallInfo::from_agent(&agent_install(Some(""), Some("manual"), Some(42))),
            None
        );
    }

    #[tokio::test]
    async fn loading_reads_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install.json");
        std::fs::write(
            &path,
            r#"{"install_id":"id-1","install_type":"docker_manual","install_time":7}"#,
        )
        .unwrap();

        let info = InstallInfo::load_from(&path).await.unwrap();

        assert_eq!(
            info,
            Some(InstallInfo {
                install_id: "id-1".into(),
                install_type: "docker_manual".into(),
                install_time: 7,
            })
        );
    }

    #[tokio::test]
    async fn loading_a_missing_file_does_not_create_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install.json");

        assert_eq!(InstallInfo::load_from(&path).await.unwrap(), None);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn loading_an_invalid_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install.json");
        std::fs::write(&path, "not json").unwrap();

        assert!(InstallInfo::load_from(&path).await.is_err());
    }
}
