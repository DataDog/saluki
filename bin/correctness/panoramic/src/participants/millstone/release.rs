//! `release`: lets the senders of a `millstone` participant that starts on release send.
//!
//! Each sender waits for the start file before it sends. The operation creates the file. A file that is there already
//! fails the operation, because the senders may have sent before the release.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::core::handle::{Handle, HandleError};
use crate::core::step::{Operation, Uses, RELEASE};

/// The file each sender waits for. It is in the participant's own file system, so no other participant sees it.
pub(super) const START_FILE: &str = "/tmp/millstone-release";

/// The operation of a `millstone` participant with `start: on_release`: it creates `start_file`, which the senders
/// wait for.
#[derive(Debug)]
pub(super) struct Release {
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
        // The shell's `noclobber` creates the file only if nothing is there. A file that is there already let the
        // senders send before the release.
        let argv = ["sh", "-c", "set -C && : >\"$1\"", "sh", self.start_file]
            .map(str::to_string)
            .to_vec();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::scripted::{observation, run_operation, Scripted};

    /// The file the release creates.
    const START: &str = "/scripted/start";

    static RELEASE: Release = Release { start_file: START };

    const LIMIT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn a_release_creates_the_file() {
        let app = Scripted {
            exit: Some((0, "")),
            ..Scripted::default()
        };
        run_operation(&RELEASE, &app, &observation(), LIMIT).await.unwrap();
        // One command creates the file, and only if nothing is there yet.
        let ran = app.ran.lock().unwrap();
        assert_eq!(ran.len(), 1, "{:?}", ran);
        assert_eq!(ran[0][..3], ["sh", "-c", "set -C && : >\"$1\""], "{:?}", ran);
        assert_eq!(ran[0][3..], ["sh", START], "{:?}", ran);
    }

    #[tokio::test]
    async fn a_release_fails_when_the_start_file_exists_already() {
        // The shell refuses to replace a file that is there already.
        let refused = Scripted {
            exit: Some((2, "sh: 1: cannot create /scripted/start: File exists")),
            ..Scripted::default()
        };
        let error = run_operation(&RELEASE, &refused, &observation(), LIMIT)
            .await
            .unwrap_err();
        let HandleError::Software(message) = error else {
            panic!("expected a software error, got {:?}", error);
        };
        assert!(message.contains("exists already"), "{}", message);
        assert!(message.contains("File exists"), "{}", message);
    }
}
