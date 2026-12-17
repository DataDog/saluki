//! Feature detection.
//!
//! This module provides helpers for detecting the presence of various "features" in the environment, such as if
//! containerd is running, and so on. Feature detection is useful for knowing what capabilities are available, and what
//! code should or shouldn't be run.
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{io::ErrorKind, net::Shutdown, os::unix::fs::FileTypeExt as _, time::Duration};

use bitmask_enum::bitmask;
#[cfg(unix)]
use socket2::{Domain, SockAddr, Socket, Type};
use tracing::debug;

mod containerd;
pub use self::containerd::ContainerdDetector;

mod detector;
pub use self::detector::FeatureDetector;

const CONTAINER_HOST_MOUNT_PATH: &str = "/host";
const LEGACY_CGROUPFS_ROOT_MARKER: &str = "/cgroup/memory/memory.stat";
#[cfg(unix)]
const SOCKET_CHECK_CONNECT_TIMEOUT: Duration = Duration::from_millis(500);

/// Features are distinct markers or indicators of a particular technology or platform that's present.
///
/// In general, features represent the type of environment that the application is running in, such as the Kubernetes
/// feature being present indicating that the application is running in Kubernetes, and so on.
#[bitmask(u16)]
#[bitmask_config(vec_debug)]
pub enum Feature {
    /// Host-mapped procfs.
    ///
    /// This implies that we're in a containerized environment and the host's procfs (`/proc`) has been mapped into the
    /// container using a `/host` prefix, resulting in a `/host/proc` path.
    HostMappedProcfs,

    /// Host-mapped cgroupfs.
    ///
    /// This implies that we're in a containerized environment and the host's cgroupfs (`/sys/fs/cgroup`) has been
    /// mapped into the container using a `/host` prefix, resulting in a `/host/sys/fs/cgroup` path.
    HostMappedCgroupfs,

    /// Legacy cgroupfs root.
    ///
    /// This implies that we're running directly on a host whose cgroups v1 hierarchy sits at `/cgroup` rather than
    /// `/sys/fs/cgroup`, which is the layout used by older Amazon Linux hosts. This is never detected in a
    /// containerized environment, where the host's hierarchy is reached through a host-mapped path instead.
    LegacyCgroupfsRoot,

    /// Containerd.
    Containerd,

    /// Azure App Services extension.
    ///
    /// This implies that the application runs in the Azure App Services extension, which sets `DD_AZURE_APP_SERVICES`
    /// to `1`.
    AzureAppServicesExtension,

    /// Amazon ECS Fargate.
    ///
    /// This implies that `ECS_FARGATE` is set, or that `AWS_EXECUTION_ENV` is `AWS_ECS_FARGATE`.
    EcsFargate,

    /// Amazon ECS Managed Instances.
    ///
    /// This implies that `AWS_EXECUTION_ENV` is `AWS_ECS_MANAGED_INSTANCES`.
    EcsManagedInstances,

    /// Kubernetes.
    ///
    /// This implies that `KUBERNETES_SERVICE_PORT` is set, which Kubernetes injects into each container, or that
    /// `KUBERNETES` is set, which a deployment can set when the injected variable isn't available.
    Kubernetes,
}

fn get_env_var_or_empty(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| String::new())
}

fn is_env_var_present(name: &str) -> bool {
    !get_env_var_or_empty(name).is_empty()
}

// See https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/pkg/config/env/environment.go#L70-L72.
fn has_ecs_fargate() -> bool {
    is_env_var_present("ECS_FARGATE") || get_env_var_or_empty("AWS_EXECUTION_ENV") == "AWS_ECS_FARGATE"
}

// See https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/pkg/config/env/environment.go#L98-L100.
fn has_ecs_managed_instances() -> bool {
    get_env_var_or_empty("AWS_EXECUTION_ENV") == "AWS_ECS_MANAGED_INSTANCES"
}

// See https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/pkg/config/env/environment.go#L30-L40.
fn has_kubernetes() -> bool {
    is_kubernetes_with(is_env_var_present)
}

fn is_kubernetes_with(is_present: impl Fn(&str) -> bool) -> bool {
    is_present("KUBERNETES_SERVICE_PORT") || is_present("KUBERNETES")
}

/// The environment variable that the Azure App Services extension sets to `1`.
///
/// No configuration setting maps to it, so the configuration system doesn't read it.
const AZURE_APP_SERVICES_ENV_VAR: &str = "DD_AZURE_APP_SERVICES";

/// Returns whether the process runs in the Azure App Services extension: the variable must be set to exactly `1`.
// See https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/pkg/serverless/env/env.go#L27-L33.
fn has_azure_app_services_extension() -> bool {
    azure_app_services_extension_from(std::env::var(AZURE_APP_SERVICES_ENV_VAR).ok().as_deref())
}

fn azure_app_services_extension_from(value: Option<&str>) -> bool {
    value == Some("1")
}

fn file_exists<P>(path: P) -> bool
where
    P: AsRef<Path>,
{
    std::fs::metadata(path).is_ok()
}

#[cfg(unix)]
fn path_empty<P>(path: P) -> bool
where
    P: AsRef<Path>,
{
    path.as_ref().as_os_str().is_empty()
}

#[cfg(unix)]
fn path_contains<P>(path: P, fragment: &str) -> bool
where
    P: AsRef<Path>,
{
    path.as_ref().to_string_lossy().contains(fragment)
}

/// Checks to see if a Unix domain sockets exists, and is reachable, at the given path.
///
/// If there is no file at the given path, or if the file isn't of the socket type, `None` is returned. If the socket
/// at the given path isn't reachable, `Some(false)` is returned. Otherwise, `Some(true)` is returned.
///
/// Reachability is determined as either being able to connect or having the permissions to do so. We do this because it
/// is likely that if no process is _currently_ listening on the socket, one will likely be in the future.
#[cfg(unix)]
fn check_unix_socket(path: &Path) -> Option<bool> {
    // Make sure the path exists and is a socket.
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) => {
            debug!(socket_path = %path.to_string_lossy(), error = %e, "Failed to get metadata for socket path.");
            return None;
        }
    };
    if !metadata.file_type().is_socket() {
        return None;
    }

    // Check to see if we can connect to the socket.
    //
    // We treat every error other than `PermissionDenied` as a non-failure, with the thought being that if the file
    // exists and is a socket, the process is potentially not listening _yet_, but likely will in the future.
    let socket = match Socket::new_raw(Domain::UNIX, Type::STREAM, None) {
        Ok(socket) => socket,
        Err(e) => {
            debug!(socket_path = %path.to_string_lossy(), error = %e, "Failed to create socket.");
            return Some(false);
        }
    };

    let socket_addr = match SockAddr::unix(path) {
        Ok(socket_addr) => socket_addr,
        Err(e) => {
            debug!(socket_path = %path.to_string_lossy(), error = %e, "Failed to create socket address.");
            return Some(false);
        }
    };

    Some(
        match socket.connect_timeout(&socket_addr, SOCKET_CHECK_CONNECT_TIMEOUT) {
            Ok(_) => {
                // Shutdown the socket, ignoring any errors.
                let _ = socket.shutdown(Shutdown::Both);

                true
            }
            Err(e) => e.kind() != ErrorKind::PermissionDenied,
        },
    )
}

#[cfg(unix)]
fn find_first_available_unix_socket<I, P>(socket_paths: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    for socket_path in socket_paths {
        let socket_path = socket_path.as_ref();
        let socket_path_str = socket_path.to_string_lossy();

        match check_unix_socket(socket_path) {
            None => {
                debug!(socket_path = %socket_path_str, "No file at socket path or not a socket.");
                continue;
            }
            Some(false) => {
                debug!(socket_path = %socket_path_str, "Found file at socket path but unreachable. (permissions?)");
                continue;
            }
            Some(true) => {
                debug!(socket_path = %socket_path_str, "Found reachable socket.");
                return Some(socket_path.to_path_buf());
            }
        }
    }

    None
}

fn is_running_inside_container() -> bool {
    // The container image sets `DOCKER_DD_AGENT`.
    // See https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/pkg/config/env/environment.go#L17-L20.
    let is_containerized = is_env_var_present("DOCKER_DD_AGENT");
    if is_containerized {
        debug!("Found non-empty DOCKER_DD_AGENT environment variable. Likely running in a container.");
    } else {
        debug!("Did not find DOCKER_DD_AGENT environment variable. Likely not running in a container.");
    }
    is_containerized
}

#[cfg(unix)]
fn is_running_inside_docker() -> bool {
    // This file is mounted into a container's filesystem by Docker itself, and implies that we're currently _inside_
    // the Docker runtime. `is_docker_present` detects the presence of the Docker runtime on the host itself, at the OS
    // level.
    file_exists("/.dockerenv")
}

#[cfg(unix)]
fn with_host_mount_prefixes<I, P>(paths: I) -> Vec<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<str>,
{
    let mut prefixes = vec![];

    // Add the provided paths as they are, joined with a leading slash, which will absolute-ize them if they are
    // relative. If we're in a containerized environment, we'll also add a "/host"-anchored version of each path.
    //
    // We do this to avoid clobbering paths in the container, such that if we mount a host path into the container, such
    // as "/var/run", it ends up as "/host/var/run" in the container, which doesn't shadow the existing "/var/run".
    let root = PathBuf::from("/");
    let host_root = PathBuf::from(CONTAINER_HOST_MOUNT_PATH);
    let is_containerized = is_running_inside_container();

    for path in paths {
        let path = path.as_ref().trim_start_matches('/');

        prefixes.push(root.join(path));

        if is_containerized {
            prefixes.push(host_root.join(path));
        }
    }

    prefixes
}

fn has_host_mapped_procfs() -> bool {
    let path = PathBuf::from(CONTAINER_HOST_MOUNT_PATH).join("proc");
    is_running_inside_container() && file_exists(&path)
}

fn has_host_mapped_cgroupfs() -> bool {
    let path = PathBuf::from(CONTAINER_HOST_MOUNT_PATH).join("sys/fs/cgroup");
    is_running_inside_container() && file_exists(&path)
}

fn has_legacy_cgroupfs_root() -> bool {
    // This layout only describes a host we run on directly. A `/cgroup` path inside our own container is not the
    // host's hierarchy, so treating it as one would point the reader at a root with no cgroups under it.
    if is_running_inside_container() {
        return false;
    }

    // Check the `memory` controller's `memory.stat`, not the `/cgroup` directory itself, because the directory can
    // exist while empty. A stat that fails for any reason other than a missing file still counts: the layout is there,
    // but the marker can't be read.
    // See https://github.com/DataDog/datadog-agent/blob/34beb40867e11e77cb77f7b9c5bcb5c3f51a2386/pkg/config/setup/fixup_init.go#L49-L55.
    match std::fs::metadata(LEGACY_CGROUPFS_ROOT_MARKER) {
        Ok(_) => true,
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::{azure_app_services_extension_from, is_kubernetes_with};

    #[test]
    fn kubernetes_is_detected_from_either_environment_variable() {
        let cases: [(&[&str], bool); 4] = [
            (&[], false),
            (&["KUBERNETES_SERVICE_PORT"], true),
            (&["KUBERNETES"], true),
            (&["KUBERNETES_SERVICE_HOST"], false),
        ];
        for (present, expected) in cases {
            assert_eq!(
                expected,
                is_kubernetes_with(|name| present.contains(&name)),
                "{present:?}"
            );
        }
    }

    #[test]
    fn the_azure_app_services_extension_needs_the_variable_set_to_exactly_one() {
        assert!(azure_app_services_extension_from(Some("1")));

        assert!(!azure_app_services_extension_from(None));
        for value in ["", "0", "true", "TRUE", " 1", "1 ", "11"] {
            assert!(!azure_app_services_extension_from(Some(value)), "value {value:?}");
        }
    }
}
