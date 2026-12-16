use std::collections::{BTreeSet, VecDeque};

use futures::future;
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::events::TestEvent;

pub const DEFAULT_CLUSTER_NAME: &str = "saluki-correctness";
const CREATE_OUTPUT_TAIL_LINES: usize = 20;

/// Manages the lifecycle of a kind cluster used by the pod backend.
///
/// On construction, ensures a cluster is running (creating one if needed) and loads
/// all required images into it. On teardown, optionally deletes the cluster.
pub struct KindLifecycle {
    cluster_name: String,
}

impl KindLifecycle {
    /// Ensures a kind cluster is running and loads all required images into it.
    ///
    /// Uses `node_image` only when it creates a cluster. If `node_image` is `None`, kind selects the node image.
    ///
    /// # Errors
    ///
    /// Returns an error if kind is not available, the cluster cannot be set up, or an image cannot be loaded.
    pub async fn ensure(
        cluster_name: String, node_image: Option<&str>, images: Vec<String>, event_tx: mpsc::UnboundedSender<TestEvent>,
    ) -> Result<Self, GenericError> {
        check_kind_installed().await?;

        let status_line = |msg: &str| {
            let _ = event_tx.send(TestEvent::StatusLine {
                message: msg.to_string(),
            });
        };

        if cluster_exists(&cluster_name).await? {
            status_line(&format!("Reusing existing kind cluster '{}'.", cluster_name));
        } else {
            match node_image {
                Some(image) => status_line(&format!(
                    "Creating kind cluster '{}' with node image '{}'...",
                    cluster_name, image
                )),
                None => status_line(&format!("Creating kind cluster '{}'...", cluster_name)),
            }
            create_cluster(&cluster_name, node_image).await?;
        }

        let unique_images: Vec<_> = images.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
        if !unique_images.is_empty() {
            load_images(&cluster_name, &unique_images, &event_tx).await?;
        }

        Ok(Self { cluster_name })
    }

    /// Deletes the kind cluster.
    pub async fn teardown(self) {
        info!("Deleting kind cluster '{}'...", self.cluster_name);
        if let Err(e) = delete_cluster(&self.cluster_name).await {
            warn!("Failed to delete kind cluster '{}': {}", self.cluster_name, e);
        }
    }
}

async fn check_kind_installed() -> Result<(), GenericError> {
    let output = Command::new("kind")
        .arg("version")
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|_| {
            generic_error!(
            "'kind' not found in PATH. Install it from https://kind.sigs.k8s.io/docs/user/quick-start/#installation"
        )
        })?;
    if !output.status.success() {
        return Err(generic_error!(
            "'kind version' exited with status {}; is kind installed correctly?",
            output.status
        ));
    }
    Ok(())
}

async fn cluster_exists(name: &str) -> Result<bool, GenericError> {
    let output = Command::new("kind")
        .kill_on_drop(true)
        .args(["get", "clusters"])
        .output()
        .await
        .error_context("Failed to list kind clusters")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout.lines().any(|l| l.trim() == name))
}

async fn create_cluster(name: &str, node_image: Option<&str>) -> Result<(), GenericError> {
    let mut command = Command::new("kind");
    command
        .kill_on_drop(true)
        .args(["create", "cluster", "--name", name, "--wait", "120s"]);
    if let Some(image) = node_image {
        command.args(["--image", image]);
    }
    let output = command
        .output()
        .await
        .error_context("Failed to spawn kind create cluster")?;

    let tail = log_cluster_output(&output.stdout, &output.stderr);
    if !output.status.success() {
        let details = if tail.is_empty() {
            String::new()
        } else {
            format!(". kind printed:\n  {tail}")
        };
        return Err(generic_error!(
            "'kind create cluster' exited with status: {}{}",
            output.status,
            details
        ));
    }
    Ok(())
}

/// Logs kind's output and returns its tail for the error message.
fn log_cluster_output(stdout: &[u8], stderr: &[u8]) -> String {
    // kind writes progress and errors to stderr, so keep that stream last.
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    let mut tail = VecDeque::with_capacity(CREATE_OUTPUT_TAIL_LINES);
    for line in stdout.lines().chain(stderr.lines()) {
        let clean = strip_ansi_codes(line.as_bytes());
        let clean = String::from_utf8_lossy(&clean);
        let clean = clean.trim();
        if !clean.is_empty() {
            debug!("[kind] {}", clean);
            if tail.len() == CREATE_OUTPUT_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(clean.to_owned());
        }
    }
    tail.make_contiguous().join("\n  ")
}

async fn delete_cluster(name: &str) -> Result<(), GenericError> {
    let status = Command::new("kind")
        .kill_on_drop(true)
        .args(["delete", "cluster", "--name", name])
        .status()
        .await
        .error_context("Failed to spawn kind delete cluster")?;
    if !status.success() {
        return Err(generic_error!("'kind delete cluster' exited with status: {}", status));
    }
    Ok(())
}

async fn load_image(cluster_name: &str, image: &str) -> Result<(), GenericError> {
    let output = Command::new("kind")
        .kill_on_drop(true)
        .args(["load", "docker-image", image, "--name", cluster_name])
        .output()
        .await
        .error_context("Failed to spawn kind load docker-image")?;
    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(generic_error!(
            "'kind load docker-image {}' exited with non-zero status\nstdout: {}\nstderr: {}",
            image,
            stdout.trim(),
            stderr.trim(),
        ));
    }
    Ok(())
}

/// Returns true if the image is already present in the local Docker daemon.
async fn image_present_locally(image: &str) -> Result<bool, GenericError> {
    let status = Command::new("docker")
        .kill_on_drop(true)
        .args(["image", "inspect", "--format", "{{.Id}}", image])
        .output()
        .await
        .error_context("Failed to spawn docker image inspect")?;
    Ok(status.status.success())
}

async fn pull_image(image: &str) -> Result<(), GenericError> {
    let status = Command::new("docker")
        .kill_on_drop(true)
        .args(["pull", image])
        .status()
        .await
        .error_context("Failed to spawn docker pull")?;
    if !status.success() {
        return Err(generic_error!("'docker pull {}' failed", image));
    }
    Ok(())
}

async fn ensure_image_present(image: &str) -> Result<(), GenericError> {
    if image_present_locally(image).await? {
        debug!("Image '{}' already present in local Docker daemon.", image);
        return Ok(());
    }
    debug!("Image '{}' not found locally, pulling...", image);
    pull_image(image)
        .await
        .with_error_context(|| format!("Image '{}' is not available locally and could not be pulled", image))
}

async fn load_images(
    cluster_name: &str, images: &[String], event_tx: &mpsc::UnboundedSender<TestEvent>,
) -> Result<(), GenericError> {
    let _ = event_tx.send(TestEvent::StatusLine {
        message: "Pulling container images (if not already present)...".to_string(),
    });

    // Ensure all images are present in the local Docker daemon before loading into kind.
    // Runs in parallel; any pull failure is fatal — kind load requires the image to be present.
    let ensure_futs: Vec<_> = images.iter().map(|img| ensure_image_present(img.as_str())).collect();
    let ensure_results = future::join_all(ensure_futs).await;
    for (img, result) in images.iter().zip(ensure_results) {
        result.with_error_context(|| format!("Failed to ensure image '{}' is available", img))?;
    }

    let _ = event_tx.send(TestEvent::StatusLine {
        message: format!("Loading images into kind cluster '{}'...", cluster_name),
    });

    let load_futs: Vec<_> = images
        .iter()
        .map(|img| load_image(cluster_name, img.as_str()))
        .collect();
    let load_results = future::join_all(load_futs).await;
    for (img, result) in images.iter().zip(load_results) {
        result.with_error_context(|| format!("Failed to load image '{}' into kind cluster '{}'", img, cluster_name))?;
    }

    Ok(())
}

/// Removes ANSI escape sequences (`ESC[...letter`) from a byte slice.
fn strip_ansi_codes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == 0x1b && input.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < input.len() && !input[i].is_ascii_alphabetic() {
                i += 1;
            }
            i += 1;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_output_tail_keeps_the_last_twenty_non_empty_lines_without_ansi_codes() {
        let stdout = (1..=25).map(|n| format!("Line {n}\n")).collect::<String>();
        let stderr = b"\n\x1b[32m   \x1b[0m\n\x1b[31mERROR: Failed to pull node image\x1b[0m\n  \n";

        let tail = log_cluster_output(stdout.as_bytes(), stderr);

        let expected = (7..=25)
            .map(|n| format!("Line {n}"))
            .chain(["ERROR: Failed to pull node image".to_owned()])
            .collect::<Vec<_>>()
            .join("\n  ");
        assert_eq!(tail, expected);
    }
}
