//! `agent-adp`'s operations on ADP's `dogstatsd` commands: `dogstatsd_capture`, `dogstatsd_replay` and
//! `dogstatsd_stats`.
//!
//! Each runs the participant's command `adp` once and answers with what it parsed from the output. The step
//! `dogstatsd_replay` runs all three, and decides whether the answers are right. The error of a command that exits
//! nonzero quotes the end of its output. That output holds the progress and the error of the command, and no
//! configuration.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::timeout;

use crate::core::handle::{Exited, Handle, HandleError};
use crate::core::step::{Operation, Uses};

/// The most of a capture's output that a message quotes.
const QUOTED: usize = 1024;

/// How much longer the backend waits for a command than `run_adp` does, so that the expiry is ours to report.
const BACKEND_SLACK: Duration = Duration::from_secs(5);

/// The most characters of a failed command's error line that the first line of its message quotes.
const ERROR_LINE_CHARS: usize = 200;

/// The line in which a failed command most likely reports why it failed: the last line that holds `ERROR`, else the
/// last line of its standard error, else the last line of its standard output. ADP's log prefix, everything up to the
/// last ` | `, is left out, and the line is cut at [`ERROR_LINE_CHARS`] characters.
fn error_line(exited: &Exited) -> Option<String> {
    let lines = |output: &[u8]| {
        String::from_utf8_lossy(output)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let (stdout, stderr) = (lines(&exited.stdout), lines(&exited.stderr));
    let line = stdout
        .iter()
        .chain(&stderr)
        .rfind(|line| line.contains("ERROR"))
        .or_else(|| stderr.last())
        .or_else(|| stdout.last())?;
    let message = line.rsplit(" | ").next().unwrap_or(line);
    if message.chars().count() > ERROR_LINE_CHARS {
        let cut: String = message.chars().take(ERROR_LINE_CHARS - 1).collect();
        Some(format!("{}…", cut))
    } else {
        Some(message.to_string())
    }
}

/// Runs `adp` with `args`, and fails if it exits nonzero. The first line of the error gives the exit code and the
/// command's error line, so that a report cut at a few hundred characters still says why the command failed. The end
/// of the output follows. A command that outlives `limit` is a software failure, as it is ADP that did not answer.
async fn run_adp(on: &Handle<'_>, name: &str, args: &[String], limit: Duration) -> Result<Exited, HandleError> {
    let env = BTreeMap::new();
    let Ok(ended) = timeout(limit, on.command("adp", args, &env, limit + BACKEND_SLACK)).await else {
        return Err(HandleError::Software(format!(
            "agent-data-plane dogstatsd {} did not exit within {:?}",
            name, limit
        )));
    };
    let exited = ended?;
    if exited.code != 0 {
        let mut message = format!("agent-data-plane dogstatsd {} exited with code {}", name, exited.code);
        if let Some(line) = error_line(&exited) {
            message.push_str(&format!(": {}", line));
        }
        return Err(HandleError::Software(exited.append_output(message)));
    }
    Ok(exited)
}

fn decode<T: for<'de> Deserialize<'de>>(name: &str, shape: &str, args: Value) -> Result<T, HandleError> {
    serde_json::from_value(args).map_err(|e| HandleError::Harness(format!("{} takes {}: {}", name, shape, e)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureArgs {
    duration_ms: u64,
}

/// `dogstatsd_capture`: starts a capture that lasts `duration_ms`, and answers `{path}`, the file it writes.
#[derive(Debug)]
pub(super) struct Capture;

#[async_trait]
impl Operation for Capture {
    fn name(&self) -> &'static str {
        "dogstatsd_capture"
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Command("adp")]
    }

    async fn run(&self, on: &Handle<'_>, args: Value, limit: Duration) -> Result<Value, HandleError> {
        let CaptureArgs { duration_ms } = decode(self.name(), "{duration_ms}", args)?;
        let argv = [
            "dogstatsd",
            "capture",
            "--duration",
            &format!("{}ms", duration_ms),
            "--compressed",
            "false",
        ]
        .map(String::from);
        let exited = run_adp(on, "capture", &argv, limit).await?;
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&exited.stdout),
            String::from_utf8_lossy(&exited.stderr)
        );
        match capture_path(&output) {
            Some(path) => Ok(json!({ "path": path })),
            None => {
                let stdout = String::from_utf8_lossy(&exited.stdout);
                let quoted: String = stdout.trim().chars().take(QUOTED).collect();
                Err(HandleError::Software(format!(
                    "DogStatsD capture did not report its output path: {}",
                    quoted
                )))
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayArgs {
    path: String,
}

/// `dogstatsd_replay`: replays the capture file `path`, and answers `{}`.
#[derive(Debug)]
pub(super) struct Replay;

#[async_trait]
impl Operation for Replay {
    fn name(&self) -> &'static str {
        "dogstatsd_replay"
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Command("adp")]
    }

    async fn run(&self, on: &Handle<'_>, args: Value, limit: Duration) -> Result<Value, HandleError> {
        let ReplayArgs { path } = decode(self.name(), "{path}", args)?;
        let argv = ["dogstatsd", "replay", "--file", &path].map(String::from);
        run_adp(on, "replay", &argv, limit).await?;
        Ok(json!({}))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatsArgs {
    duration_secs: u64,
}

/// `dogstatsd_stats`: collects statistics for `duration_secs`, and answers `{metrics}`, the name in each row.
#[derive(Debug)]
pub(super) struct Stats;

#[async_trait]
impl Operation for Stats {
    fn name(&self) -> &'static str {
        "dogstatsd_stats"
    }

    fn uses(&self) -> &'static [Uses] {
        &[Uses::Command("adp")]
    }

    async fn run(&self, on: &Handle<'_>, args: Value, limit: Duration) -> Result<Value, HandleError> {
        let StatsArgs { duration_secs } = decode(self.name(), "{duration_secs}", args)?;
        let argv = ["dogstatsd", "stats", "--duration-secs", &duration_secs.to_string()].map(String::from);
        let exited = run_adp(on, "stats", &argv, limit).await?;
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&exited.stdout),
            String::from_utf8_lossy(&exited.stderr)
        );
        Ok(json!({ "metrics": stats_metrics(&output) }))
    }
}

/// The path a capture reports, from the line `Data will be written to '<path>'`.
fn capture_path(output: &str) -> Option<&str> {
    let (_, after_prefix) = output.rsplit_once("Data will be written to '")?;
    let (path, _) = after_prefix.split_once('\'')?;
    Some(path)
}

/// The first cell of each row of the statistics table, which is a metric's name.
fn stats_metrics(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter_map(|line| {
            let (metric, _) = line.trim_start().strip_prefix('|')?.split_once('|')?;
            Some(metric.trim())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use tokio::io::{AsyncWrite, AsyncWriteExt as _};
    use tokio::time::Instant;

    use super::*;
    use crate::core::backends::{Exec, Realized};
    use crate::core::case::{self, CASE_FILE};
    use crate::core::observe::Observation;
    use crate::core::participant::Os;
    use crate::core::plan::plan;
    use crate::core::reference::Values;
    use crate::core::registry::Registry;

    /// A participant in which every command writes `stdout` and `stderr`, then exits with `code`.
    #[derive(Debug)]
    struct Exits {
        code: i64,
        stdout: &'static str,
        stderr: &'static str,
    }

    #[async_trait]
    impl Realized for Exits {
        async fn exec(
            &self, _exec: Exec, stdout: &mut (dyn AsyncWrite + Send + Unpin),
            stderr: &mut (dyn AsyncWrite + Send + Unpin), _deadline: Instant,
        ) -> Result<i64, HandleError> {
            stdout.write_all(self.stdout.as_bytes()).await.unwrap();
            stderr.write_all(self.stderr.as_bytes()).await.unwrap();
            Ok(self.code)
        }

        async fn has_exited(&self) -> bool {
            false
        }

        async fn read_file(&self, _path: &str, _deadline: Instant) -> Result<Option<Vec<u8>>, HandleError> {
            Ok(None)
        }

        fn host_port(&self, _endpoint: &str) -> Option<u16> {
            None
        }
    }

    #[tokio::test]
    async fn a_replay_that_exits_nonzero_quotes_its_output() {
        let suite = tempfile::tempdir().unwrap();
        let dir = suite.path().join("replay");
        std::fs::create_dir(&dir).unwrap();
        let config = r#"
timeout: 1m
subject_os: [linux]
participants:
  app:
    subject: true
    image: alpine:3.20
    commands:
      adp: [agent-data-plane]
procedure: []
"#;
        std::fs::write(dir.join(CASE_FILE), config).unwrap();
        let registry = Registry::default();
        let case = case::load(&dir, &registry).unwrap();
        let plan = plan(&case, Os::Linux, &registry, &BTreeMap::new()).unwrap();
        let values = Values::of_plan(&plan.participants);
        let observation = Observation::new(["main"]);
        let realized = Exits {
            code: 1,
            stdout: "Preparing DogStatsD replay from '/c'.\n",
            stderr: "ERROR Failed to replay DogStatsD traffic: DogStatsD replay already in progress.\n",
        };
        let handle = Handle::new("app", &plan.participants["app"], &realized, &values, &observation);

        let error = Replay
            .run(&handle, json!({ "path": "/c" }), Duration::from_secs(5))
            .await
            .expect_err("a replay that exits 1 fails");

        assert_eq!(
            error,
            HandleError::Software(
                "agent-data-plane dogstatsd replay exited with code 1: \
                 ERROR Failed to replay DogStatsD traffic: DogStatsD replay already in progress.\n\
                 standard output:\nPreparing DogStatsD replay from '/c'.\n\
                 standard error:\nERROR Failed to replay DogStatsD traffic: DogStatsD replay already in progress."
                    .to_string()
            )
        );
    }

    #[test]
    fn error_line_prefers_the_last_error_and_drops_the_log_prefix() {
        let exited = |stdout: &str, stderr: &str| Exited {
            code: 1,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };

        // ADP's log line, with its prefix left out. It wins over a later line that is not an error.
        let logged = exited(
            "2026-12-11 14:12:15 UTC | DATAPLANE | ERROR | (bin/agent-data-plane/src/cli/dogstatsd.rs:203) | \
             Failed to replay DogStatsD traffic: DogStatsD replay already in progress.\n\
             Preparing DogStatsD replay from '/c'.\n",
            "",
        );
        assert_eq!(
            error_line(&logged).as_deref(),
            Some("Failed to replay DogStatsD traffic: DogStatsD replay already in progress.")
        );

        // Without an error line, the last line of standard error, then of standard output.
        assert_eq!(error_line(&exited("out\n", "err\n\n")).as_deref(), Some("err"));
        assert_eq!(error_line(&exited("out\n", "")).as_deref(), Some("out"));
        assert_eq!(error_line(&exited("", " \n")), None);

        let long = exited(&"x".repeat(ERROR_LINE_CHARS + 10), "");
        let line = error_line(&long).unwrap();
        assert_eq!(line.chars().count(), ERROR_LINE_CHARS);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn capture_path_is_read_from_cli_output() {
        let output = "2026-01-01T00:00:00Z INFO Capture started. Data will be written to '/tmp/capture.dog'.";

        assert_eq!(capture_path(output), Some("/tmp/capture.dog"));
    }

    #[test]
    fn stats_metrics_are_the_names_in_the_table() {
        let output = concat!(
            "+------------------+------+-------+-----------+\n",
            "| Metric           | Tags | Count | Last Seen |\n",
            "+------------------+------+-------+-----------+\n",
            "| replay.requests  |      | 1     |           |\n",
            "+------------------+------+-------+-----------+\n",
        );

        assert!(stats_metrics(output).contains(&"replay.requests"));
        assert!(!stats_metrics(output).contains(&"replay.request"));
    }
}
