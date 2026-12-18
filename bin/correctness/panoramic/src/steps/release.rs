//! `release`: lets participants that start on release send.

use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::Instant;

use super::stopped;
use crate::core::case::Timeout;
use crate::core::record::StepStatus;
use crate::core::step::{Need, Step, StepContext, StepFactory, StepFields, StepPurpose, StepReport, RELEASE};

pub(super) struct ReleaseFactory;

impl StepFactory for ReleaseFactory {
    fn name(&self) -> &'static str {
        "release"
    }

    fn purpose(&self) -> StepPurpose {
        StepPurpose::Action
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let step = fields.decode::<ReleaseParticipants>()?;
        let names = step.on.names();
        if names.is_empty() {
            return Err("on names at least one participant".to_string());
        }
        let mut seen = BTreeSet::new();
        if let Some(twice) = names.iter().find(|name| !seen.insert(name.as_str())) {
            return Err(format!("on names '{}' twice", twice));
        }
        Ok(Box::new(step))
    }
}

/// One participant, or a list of them.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Participants {
    One(String),
    Many(Vec<String>),
}

impl Participants {
    fn names(&self) -> &[String] {
        match self {
            Self::One(name) => std::slice::from_ref(name),
            Self::Many(names) => names,
        }
    }
}

/// Releases each participant of `on`, in order, within `timeout`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseParticipants {
    on: Participants,
    timeout: Timeout,
}

impl ReleaseParticipants {
    /// The participants that the step releases.
    fn released(&self) -> &[String] {
        self.on.names()
    }
}

#[async_trait]
impl Step for ReleaseParticipants {
    fn name(&self) -> &'static str {
        "release"
    }

    fn needs(&self) -> Vec<Need> {
        self.released()
            .iter()
            .map(|name| Need::Operation(name.clone(), RELEASE.to_string()))
            .collect()
    }

    fn budget(&self) -> Duration {
        self.timeout.duration
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let mut released: Vec<&str> = Vec::new();
        for name in self.released() {
            let result = async {
                let handle = cx.handle(name)?;
                let limit = cx.deadline.saturating_duration_since(Instant::now());
                handle.op(RELEASE, Value::Null, limit).await
            }
            .await;
            if let Err(error) = result {
                let mut report = stopped(error);
                let before = if released.is_empty() {
                    "no participant".to_string()
                } else {
                    released
                        .iter()
                        .map(|name| format!("'{}'", name))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let cause = report.message.trim_end_matches('.');
                report.message = format!(
                    "Could not release '{}': {}. The step released {} before it.",
                    name, cause, before
                );
                return report;
            }
            released.push(name);
        }
        let names = released.iter().map(|name| format!("'{}'", name)).collect::<Vec<_>>();
        StepReport {
            status: StepStatus::Passed,
            message: format!("Released {}.", names.join(", ")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::scripted::{observation, run, run_with_peer, Scripted, START_FILE};
    use super::*;

    /// The line a sender writes before it waits for the start file.
    fn waiting() -> String {
        format!(
            "INFO millstone::driver: Waiting for start file '{}' to exist.",
            START_FILE
        )
    }

    fn touches() -> Scripted {
        Scripted {
            exit: Some((0, "")),
            ..Scripted::default()
        }
    }

    #[test]
    fn on_names_at_least_one_participant_once() {
        let build = |fields: &str| ReleaseFactory.build(&StepFields::of(serde_saphyr::from_str(fields).unwrap()));
        assert!(build("{on: load, timeout: 5s}").is_ok());
        assert!(build("{on: [load, probe], timeout: 5s}").is_ok());
        let empty = build("{on: [], timeout: 5s}").err().unwrap();
        assert!(empty.contains("at least one"), "{}", empty);
        let twice = build("{on: [load, load], timeout: 5s}").err().unwrap();
        assert!(twice.contains("'load' twice"), "{}", twice);
    }

    #[tokio::test]
    async fn a_release_creates_the_file_once_every_sender_waits() {
        let observation = observation();
        observation.line("main", waiting());
        observation.line("job", waiting());
        let app = touches();
        let report = run(&ReleaseFactory, "{on: app, timeout: 5s}", &app, &observation).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
        assert_eq!(report.message, "Released 'app'.");
        // One command creates the file, and only if nothing is there yet.
        let ran = app.ran.lock().unwrap();
        assert_eq!(ran.len(), 1, "{:?}", ran);
        assert_eq!(ran[0][..3], ["sh", "-c", "set -C && : >\"$1\""], "{:?}", ran);
        assert_eq!(ran[0][3..], ["sh", START_FILE], "{:?}", ran);
    }

    #[tokio::test]
    async fn a_release_fails_when_a_sender_does_not_wait() {
        // `job` sends at once, as a millstone that ignores the start file would.
        let observation = observation();
        observation.line("main", waiting());
        observation.line("job", "INFO millstone::driver: Sent 1000 payloads.".to_string());
        let report = run(&ReleaseFactory, "{on: app, timeout: 1s}", &touches(), &observation).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(report.message.contains("not every sender waits"), "{}", report.message);
        assert!(report.message.contains("'job'"), "{}", report.message);
        assert!(!report.message.contains("'main'"), "{}", report.message);
    }

    #[tokio::test]
    async fn a_release_fails_when_the_start_file_exists_already() {
        let observation = observation();
        observation.line("main", waiting());
        observation.line("job", waiting());
        // The shell refuses to replace a file that is there already.
        let refused = Scripted {
            exit: Some((2, "sh: 1: cannot create /scripted/start: File exists")),
            ..Scripted::default()
        };
        let report = run(&ReleaseFactory, "{on: app, timeout: 5s}", &refused, &observation).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(report.message.contains("exists already"), "{}", report.message);
        assert!(report.message.contains("File exists"), "{}", report.message);
    }

    #[tokio::test]
    async fn a_failed_release_names_the_participants_released_before_it() {
        let observation = observation();
        observation.line("main", waiting());
        observation.line("job", waiting());
        // `peer` has no process `job`, so its release fails.
        let report = run_with_peer(
            &ReleaseFactory,
            "{on: [app, peer], timeout: 5s}",
            &touches(),
            &Scripted::default(),
            &observation,
        )
        .await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.starts_with("Could not release 'peer'"),
            "{}",
            report.message
        );
        assert!(
            report.message.ends_with("The step released 'app' before it."),
            "{}",
            report.message
        );
    }

    #[tokio::test]
    async fn a_release_fails_when_a_sender_exited_after_it_said_that_it_waits() {
        let observation = observation();
        observation.line("main", waiting());
        observation.line("job", waiting());
        // `main` is observed through the container, which has exited.
        observation.exited(Ok(1));
        let app = touches();
        let report = run(&ReleaseFactory, "{on: app, timeout: 5s}", &app, &observation).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.contains("not every sender still waits"),
            "{}",
            report.message
        );
        assert!(
            report.message.contains("'main' exited with code 1"),
            "{}",
            report.message
        );
        assert!(app.ran.lock().unwrap().is_empty(), "the release created the file");
    }
}
