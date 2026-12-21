//! `release`: lets the senders of a `millstone` participant that starts on release send.
//!
//! Each sender waits for the start file before it sends. The operation first waits until each sender says that it
//! waits for the file, so a sender that does not wait, or that has already exited, fails the operation and not a later
//! comparison. Then it checks that each sender still runs, and creates the file. A file that is there already fails the
//! operation, because the senders may have sent before the release.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::time::{sleep_until, Instant};

use crate::core::handle::{Handle, HandleError};
use crate::core::observe::ProcessExit;
use crate::core::step::{Operation, Uses, RELEASE};

/// The file each sender waits for. It is in the participant's own file system, so no other participant sees it.
pub(super) const START_FILE: &str = "/tmp/millstone-release";

/// The senders of the participant, which each wait for the file.
pub(super) const SENDER_PROCESSES: &[&str] = &["comparison", "baseline"];

/// How often to read the senders' output.
const POLL: Duration = Duration::from_millis(100);

/// How long to give the senders to report their exits. The release reads them before it creates the file, and again
/// for the message of a failure, so the step's slack must hold two reads.
const EXIT_LIMIT: Duration = Duration::from_secs(2);

/// Time past the deadline that the command that creates the file gets, so that a sender that says that it waits just
/// before the deadline does not fail the release. The exit reads and this fit in the step's slack.
const CREATE_SLACK: Duration = Duration::from_secs(5);

/// The operation of a `millstone` participant with `start: on_release`: it releases the processes `senders`, which each
/// wait for `start_file`.
#[derive(Debug)]
pub(super) struct Release {
    pub(super) senders: &'static [&'static str],
    pub(super) start_file: &'static str,
}

#[async_trait]
impl Operation for Release {
    fn name(&self) -> &'static str {
        RELEASE
    }

    fn uses(&self) -> &'static [Uses] {
        &[]
    }

    async fn run(&self, on: &Handle<'_>, _args: Value, limit: Duration) -> Result<Value, HandleError> {
        let deadline = Instant::now() + limit;
        // millstone writes this line before it waits, with the path it waits for.
        let waiting = format!("Waiting for start file '{}'", self.start_file);
        loop {
            let mut not_waiting = Vec::new();
            for &sender in self.senders {
                if !says(on, sender, &waiting)? {
                    not_waiting.push(sender);
                }
            }
            if not_waiting.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(HandleError::Software(format!(
                    "not every sender waits for its start file, so payloads may have gone out before the release: {}",
                    states(on, &not_waiting).await
                )));
            }
            sleep_until((Instant::now() + POLL).min(deadline)).await;
        }
        // A sender that exited after it said that it waits sends nothing once released.
        let exits = self
            .senders
            .iter()
            .map(|&sender| async move { (sender, on.exit(sender, EXIT_LIMIT).await) });
        let exited = futures::future::join_all(exits)
            .await
            .into_iter()
            .filter(|(_, exit)| !matches!(exit, Ok(ProcessExit::Running)))
            .map(|(sender, _)| sender)
            .collect::<Vec<_>>();
        if !exited.is_empty() {
            return Err(HandleError::Software(format!(
                "not every sender still waits for its start file: {}",
                states(on, &exited).await
            )));
        }
        // The shell's `noclobber` creates the file only if nothing is there. A file that is there already let the
        // senders send before the release.
        let argv = ["sh", "-c", "set -C && : >\"$1\"", "sh", self.start_file]
            .map(str::to_string)
            .to_vec();
        let limit = deadline.saturating_duration_since(Instant::now()) + CREATE_SLACK;
        let created = on.exec(argv, BTreeMap::new(), limit).await?;
        if created.code != 0 {
            let message = format!(
                "Could not create the start file {}, or it exists already: the shell exited with code {}.",
                self.start_file, created.code
            );
            return Err(HandleError::Software(created.with_output(message)));
        }
        Ok(Value::Null)
    }
}

/// Whether a line of the output of `process`, ended or not, holds `text`.
fn says(on: &Handle<'_>, process: &str, text: &str) -> Result<bool, HandleError> {
    let said = on.output(process)?.borrow().iter().any(|line| line.contains(text));
    Ok(said || on.output_unterminated(process).iter().any(|line| line.contains(text)))
}

/// What each of `senders` is doing, for a message. The senders are observed at the same time, within one limit.
async fn states(on: &Handle<'_>, senders: &[&str]) -> String {
    let states = senders.iter().map(|&sender| async move {
        let state = match on.exit(sender, EXIT_LIMIT).await {
            Ok(ProcessExit::Running) => "is running".to_string(),
            Ok(ProcessExit::Exited(status)) => format!("exited with {}", status),
            Ok(ProcessExit::Undetermined(why)) => format!("is in an undetermined state: {}", why),
            Err(e) => format!("could not be observed: {}", e),
        };
        format!("'{}' {}", sender, state)
    });
    futures::future::join_all(states).await.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::scripted::{observation, run_operation, Scripted};

    /// The file the release creates, once the scripted participant's processes `main` and `job` say that they wait.
    const START: &str = "/scripted/start";

    static RELEASE: Release = Release {
        senders: &["main", "job"],
        start_file: START,
    };

    const LIMIT: Duration = Duration::from_secs(5);

    /// The line a sender writes before it waits for the start file.
    fn waiting() -> String {
        format!("INFO millstone::driver: Waiting for start file '{}' to exist.", START)
    }

    fn creates() -> Scripted {
        Scripted {
            exit: Some((0, "")),
            ..Scripted::default()
        }
    }

    #[tokio::test]
    async fn a_release_creates_the_file_once_every_sender_waits() {
        let observation = observation();
        observation.line("main", waiting());
        observation.line("job", waiting());
        let app = creates();
        run_operation(&RELEASE, &app, &observation, LIMIT).await.unwrap();
        // One command creates the file, and only if nothing is there yet.
        let ran = app.ran.lock().unwrap();
        assert_eq!(ran.len(), 1, "{:?}", ran);
        assert_eq!(ran[0][..3], ["sh", "-c", "set -C && : >\"$1\""], "{:?}", ran);
        assert_eq!(ran[0][3..], ["sh", START], "{:?}", ran);
    }

    #[tokio::test]
    async fn a_release_fails_when_a_sender_does_not_wait() {
        // `job` sends at once, as a millstone that ignores the start file would.
        let observation = observation();
        observation.line("main", waiting());
        observation.line("job", "INFO millstone::driver: Sent 1000 payloads.".to_string());
        let app = creates();
        let error = run_operation(&RELEASE, &app, &observation, Duration::from_secs(1))
            .await
            .unwrap_err();
        let HandleError::Software(message) = error else {
            panic!("expected a software error, got {:?}", error);
        };
        assert!(message.contains("not every sender waits"), "{}", message);
        assert!(message.contains("'job'"), "{}", message);
        assert!(!message.contains("'main'"), "{}", message);
        assert!(app.ran.lock().unwrap().is_empty(), "the release created the file");
    }

    #[tokio::test]
    async fn a_release_fails_when_a_sender_exited_after_it_said_that_it_waits() {
        let observation = observation();
        observation.line("main", waiting());
        observation.line("job", waiting());
        // `main` is observed through the container, which has exited.
        observation.exited(Ok(1));
        let app = creates();
        let error = run_operation(&RELEASE, &app, &observation, LIMIT).await.unwrap_err();
        let HandleError::Software(message) = error else {
            panic!("expected a software error, got {:?}", error);
        };
        assert!(message.contains("not every sender still waits"), "{}", message);
        assert!(message.contains("'main' exited with code 1"), "{}", message);
        assert!(app.ran.lock().unwrap().is_empty(), "the release created the file");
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
        let error = run_operation(&RELEASE, &refused, &observation, LIMIT)
            .await
            .unwrap_err();
        let HandleError::Software(message) = error else {
            panic!("expected a software error, got {:?}", error);
        };
        assert!(message.contains("exists already"), "{}", message);
        assert!(message.contains("File exists"), "{}", message);
    }
}
