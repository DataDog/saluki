//! `add_ephemeral_container`: a container added to a running pod, as `kubectl debug` adds one.
//!
//! The container joins the pod under its own name, so the pod's workload metadata changes while the case runs. A pod's
//! ephemeral containers cannot be removed: each stays until the pod ends.

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;

use super::stopped;
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::record::StepStatus;
use crate::core::step::{Need, Step, StepContext, StepFactory, StepFields, StepPurpose, StepReport};

pub(super) struct AddEphemeralContainerFactory;

impl StepFactory for AddEphemeralContainerFactory {
    fn name(&self) -> &'static str {
        "add_ephemeral_container"
    }

    fn purpose(&self) -> StepPurpose {
        StepPurpose::Action
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let step = fields.decode::<AddEphemeralContainer>()?;
        if step.name.is_empty() || step.image.is_empty() {
            return Err("name and image must not be empty".to_string());
        }
        if step.command.is_empty() {
            return Err("command is a non-empty list: the program, then its arguments".to_string());
        }
        Ok(Box::new(step))
    }
}

/// Passes once the pod of participant `on` runs a container named `name`, which runs `command` from `image`, within
/// `timeout`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AddEphemeralContainer {
    on: String,
    name: String,
    image: String,
    command: Vec<String>,
    timeout: Timeout,
}

#[async_trait]
impl Step for AddEphemeralContainer {
    fn name(&self) -> &'static str {
        "add_ephemeral_container"
    }

    fn needs(&self) -> Vec<Need> {
        vec![Need::Participant(self.on.clone())]
    }

    fn budget(&self) -> Duration {
        self.timeout.duration
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let ran = async {
            let handle = cx.handle(&self.on)?;
            handle
                .add_container(&self.name, &self.image, self.command.clone(), self.timeout.duration)
                .await?;
            Ok::<_, HandleError>(StepReport {
                status: StepStatus::Passed,
                message: format!("'{}' runs container '{}' from {}.", self.on, self.name, self.image),
            })
        };
        ran.await.unwrap_or_else(stopped)
    }
}
