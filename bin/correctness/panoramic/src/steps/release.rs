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
    use super::*;
    use crate::fakes::scripted::{observation, run, run_with_peer, Scripted, RELEASE_FILE};

    /// A participant whose `release` operation succeeds.
    fn releases() -> Scripted {
        Scripted {
            files: [(RELEASE_FILE, Ok(b"null".to_vec()))].into(),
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
    async fn a_release_releases_each_participant() {
        let report = run_with_peer(
            &ReleaseFactory,
            "{on: [app, peer], timeout: 5s}",
            &releases(),
            &releases(),
            &observation(),
        )
        .await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);
        assert_eq!(report.message, "Released 'app', 'peer'.");
    }

    #[tokio::test]
    async fn a_failed_release_names_the_participants_released_before_it() {
        // `peer`'s operation answers with no JSON, which is a software error.
        let report = run_with_peer(
            &ReleaseFactory,
            "{on: [app, peer], timeout: 5s}",
            &releases(),
            &Scripted::default(),
            &observation(),
        )
        .await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.starts_with("Could not release 'peer'"),
            "{}",
            report.message
        );
        assert!(
            report.message.ends_with(". The step released 'app' before it."),
            "{}",
            report.message
        );
    }

    #[tokio::test]
    async fn a_release_that_fails_first_names_no_participant_released() {
        let report = run(
            &ReleaseFactory,
            "{on: app, timeout: 5s}",
            &Scripted::default(),
            &observation(),
        )
        .await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report.message.ends_with("The step released no participant before it."),
            "{}",
            report.message
        );
    }
}
