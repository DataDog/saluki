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
pub(crate) struct Release {
    pub(crate) senders: &'static [&'static str],
    pub(crate) start_file: &'static str,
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
