//! Steps: the assertions and actions a case's procedure runs.
//!
//! Each step decodes its own fields strictly and reaches a participant only through the handle its context gives it.
//! A problem of the mechanism, a [`HandleError::Harness`], makes the step `errored`; a condition that does not hold, or
//! a [`HandleError::Software`], makes it `failed`.

use std::time::Duration;

use crate::core::handle::HandleError;
use crate::core::record::StepStatus;
use crate::core::registry::Registry;
use crate::core::step::StepReport;

pub(crate) mod analysis;
mod compare;
mod config_key_equals;
mod config_set;
mod dogstatsd_replay;
mod exec;
mod exits_with;
mod file_contains;
mod http_check;
mod http_request;
pub(crate) mod intake;
mod intake_has_metric;
mod log;
mod port_listening;
mod process_stable_for;
mod release;
mod send;
mod send_otlp_logs;
mod workload_has;

/// How often a step that waits for something looks again.
const POLL: Duration = Duration::from_millis(100);

/// How long one attempt of a step that probes or requests an endpoint may take.
const ATTEMPT: Duration = Duration::from_secs(5);

/// How long past the step's deadline the participant is given to end a command, so that a command that outlives the
/// step is reported by the step and not as a problem of the mechanism.
const EXEC_SLACK: Duration = Duration::from_secs(5);

/// Registers every step.
pub(crate) fn register(registry: &mut Registry) {
    registry.add_step(Box::new(compare::CompareFactory));
    registry.add_step(Box::new(config_key_equals::ConfigKeyEqualsFactory));
    registry.add_step(Box::new(config_set::ConfigSetFactory));
    registry.add_step(Box::new(dogstatsd_replay::DogstatsdReplayFactory));
    registry.add_step(Box::new(exec::ExecFactory));
    registry.add_step(Box::new(exits_with::ExitsWithFactory));
    registry.add_step(Box::new(file_contains::FileContainsFactory));
    registry.add_step(Box::new(http_check::HttpCheckFactory));
    registry.add_step(Box::new(http_request::HttpRequestFactory));
    registry.add_step(Box::new(intake::IntakeFromFactory));
    registry.add_step(Box::new(intake::IntakeSettledFactory));
    registry.add_step(Box::new(intake_has_metric::IntakeHasMetricFactory));
    registry.add_step(Box::new(log::LogContainsFactory));
    registry.add_step(Box::new(log::LogNotContainsFactory));
    registry.add_step(Box::new(port_listening::PortListeningFactory));
    registry.add_step(Box::new(process_stable_for::ProcessStableForFactory));
    registry.add_step(Box::new(release::ReleaseFactory));
    registry.add_step(Box::new(send::SendFactory));
    registry.add_step(Box::new(send_otlp_logs::SendOtlpLogsFactory));
    registry.add_step(Box::new(workload_has::WorkloadHasFactory));
}

/// The report of a step stopped by `error`: `errored` when the mechanism failed, `failed` when the software answered
/// badly.
fn stopped(error: HandleError) -> StepReport {
    match error {
        HandleError::Harness(message) => StepReport {
            status: StepStatus::Errored,
            message,
        },
        HandleError::Software(message) => StepReport {
            status: StepStatus::Failed,
            message,
        },
    }
}

/// The processes a step watches, for a message: the one named, or every process of the participant.
fn described(on: &str, process: Option<&str>) -> String {
    match process {
        Some(process) => format!("process '{}' of '{}'", process, on),
        None => format!("every process of '{}'", on),
    }
}
