//! `dogstatsd_replay`: captures DogStatsD traffic, replays the capture, and checks the statistics.

use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};

use super::stopped;
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::record::StepStatus;
use crate::core::step::{EndpointOperation, Need, Step, StepContext, StepFactory, StepFields, StepPurpose, StepReport};

/// The operations the step runs.
const CAPTURE: &str = "dogstatsd_capture";
const REPLAY: &str = "dogstatsd_replay";
const STATS: &str = "dogstatsd_stats";

/// How long to wait between rounds of replay and statistics.
const ROUND_PAUSE: Duration = Duration::from_millis(50);

pub(super) struct DogstatsdReplayFactory;

impl StepFactory for DogstatsdReplayFactory {
    fn name(&self) -> &'static str {
        "dogstatsd_replay"
    }

    fn purpose(&self) -> StepPurpose {
        StepPurpose::Action
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        let step = fields.decode::<DogstatsdReplay>()?;
        if step.payloads.is_empty() {
            return Err("payloads must hold at least one payload".to_string());
        }
        if step.stats_duration.duration.subsec_nanos() != 0 {
            return Err(format!(
                "stats_duration '{}' must be a whole number of seconds",
                step.stats_duration.text
            ));
        }
        Ok(Box::new(step))
    }
}

/// Starts a capture on `on`, and sends each payload to its endpoint `endpoint` while the capture runs. It waits
/// `payload_interval` between payloads if that is set. The capture lasts `capture_duration`. Then, until `timeout`, it
/// replays the capture and collects statistics together, and the statistics take `stats_duration`. Passes once the
/// statistics hold every one of `expected_metrics`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DogstatsdReplay {
    on: String,
    endpoint: String,
    payloads: Vec<String>,
    payload_interval: Option<Timeout>,
    capture_duration: Timeout,
    stats_duration: Timeout,
    expected_metrics: Vec<String>,
    timeout: Timeout,
}

impl DogstatsdReplay {
    /// The expected metrics that the answer of `dogstatsd_stats` lacks.
    fn missing(&self, answer: &Value) -> Result<Vec<String>, HandleError> {
        let metrics = answer
            .get("metrics")
            .and_then(Value::as_array)
            .ok_or_else(|| HandleError::Harness(format!("{} answered without a list of metrics", STATS)))?;
        Ok(self
            .expected_metrics
            .iter()
            .filter(|expected| !metrics.iter().any(|metric| metric.as_str() == Some(expected)))
            .cloned()
            .collect())
    }
}

/// What the rounds of replay and statistics found, for the report at the deadline or on a statistics error.
///
/// A round can fail in a way that the next round does not repeat, and a later failure can hide the first one, so the
/// report gives the first and the last replay error.
#[derive(Debug, Default)]
struct Rounds {
    /// The number of rounds that ended.
    ended: usize,
    /// The number of rounds whose replay failed.
    failed_replays: usize,
    /// The round of the first replay error, and the error.
    first_replay_error: Option<(usize, HandleError)>,
    /// The round of the last replay error, and the error.
    last_replay_error: Option<(usize, HandleError)>,
    /// The round of the last replay that exited 0, and the expected metrics that its statistics lack.
    last_missing: Option<(usize, Vec<String>)>,
    /// Whether a replay reached ADP. At the deadline, this makes the step `failed` and not `errored`, even when the
    /// error is the harness's.
    replay_ran: bool,
}

impl Rounds {
    /// Records a round whose replay failed with `error`.
    fn replay_failed(&mut self, error: HandleError) {
        self.ended += 1;
        self.failed_replays += 1;
        self.replay_ran |= matches!(error, HandleError::Software(_));
        if self.first_replay_error.is_none() {
            self.first_replay_error = Some((self.ended, error.clone()));
        }
        self.last_replay_error = Some((self.ended, error));
    }

    /// Records a round whose replay exited 0, and whose statistics lack the expected metrics `missing`.
    fn replayed(&mut self, missing: Vec<String>) {
        self.ended += 1;
        self.replay_ran = true;
        self.last_missing = Some((self.ended, missing));
    }

    /// What the rounds found: one line for each kind of failure, then the output of the replays that failed.
    ///
    /// The one-line summaries come first, so that a report cut at a few hundred characters, such as the failure message
    /// of a test report, still says why each replay failed. A replay error's first line holds its cause, and the lines after it
    /// hold the command's output, which differs from round to round.
    fn findings(&self) -> String {
        let headline = |error: &HandleError| error.to_string().lines().next().unwrap_or_default().to_string();
        let mut lines = Vec::new();
        let mut errors = Vec::new();
        if let Some((first_round, first)) = &self.first_replay_error {
            lines.push(format!(
                "Failed to replay DogStatsD capture in {} of {} round(s).",
                self.failed_replays, self.ended
            ));
            lines.push(format!("Round {}: {}", first_round, headline(first)));
            errors.push((first_round, first));
            if let Some((last_round, last)) = self
                .last_replay_error
                .as_ref()
                .filter(|(_, last)| headline(last) != headline(first))
            {
                lines.push(format!("Round {}: {}", last_round, headline(last)));
                errors.push((last_round, last));
            }
        }
        if let Some((round, missing)) = &self.last_missing {
            let mut line = format!(
                "DogStatsD replay statistics did not contain expected metric(s): {}",
                missing.join(", ")
            );
            if self.failed_replays > 0 {
                line.push_str(&format!(" (round {}, the last replay that exited 0)", round));
            }
            lines.push(line);
        }
        for (round, error) in errors {
            let error = error.to_string();
            if let Some((_, rest)) = error.split_once('\n') {
                lines.push(format!("Round {} output:\n{}", round, rest));
            }
        }
        lines.join("\n")
    }

    /// The report at the deadline.
    fn deadline_passed(&self) -> StepReport {
        let status = if self.replay_ran {
            StepStatus::Failed
        } else {
            StepStatus::Errored
        };
        StepReport {
            status,
            message: self.findings(),
        }
    }

    /// The report of a statistics run that failed with `error`. An earlier replay that reached ADP keeps the step
    /// `failed`, even when the error is the harness's.
    fn stats_failed(&self, error: HandleError) -> StepReport {
        let mut report = match (error, self.replay_ran) {
            (HandleError::Software(message), _) | (HandleError::Harness(message), true) => StepReport {
                status: StepStatus::Failed,
                message,
            },
            (error, false) => stopped(error),
        };
        report.message = format!("Failed to collect DogStatsD replay statistics: {}", report.message);
        if self.ended > 0 {
            report
                .message
                .push_str(&format!("\nEarlier rounds: {}", self.findings()));
        }
        report
    }
}

/// `error` with `prefix` before its message.
fn prefixed(prefix: &str, error: HandleError) -> HandleError {
    match error {
        HandleError::Harness(message) => HandleError::Harness(format!("{}{}", prefix, message)),
        HandleError::Software(message) => HandleError::Software(format!("{}{}", prefix, message)),
    }
}

#[async_trait]
impl Step for DogstatsdReplay {
    fn name(&self) -> &'static str {
        "dogstatsd_replay"
    }

    fn needs(&self) -> Vec<Need> {
        let on = |operation: &str| Need::Operation(self.on.clone(), operation.to_string());
        vec![
            on(CAPTURE),
            on(REPLAY),
            on(STATS),
            Need::Endpoint(self.on.clone(), self.endpoint.clone(), EndpointOperation::Send),
        ]
    }

    /// One timeout for the capture, one for each payload's send, and two for the replay and statistics rounds, because
    /// the last round can start just before the deadline. Then the capture's duration, the waits between payloads and
    /// the pause between rounds.
    fn budget(&self) -> Duration {
        let sends = u32::try_from(self.payloads.len()).unwrap_or(u32::MAX);
        let waits = sends.saturating_sub(1);
        let interval = self
            .payload_interval
            .as_ref()
            .map_or(Duration::ZERO, |interval| interval.duration);
        self.timeout.duration.saturating_mul(sends.saturating_add(3))
            + interval.saturating_mul(waits)
            + self.capture_duration.duration
            + ROUND_PAUSE
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let limit = self.timeout.duration;
        let ran = async {
            let handle = cx.handle(&self.on)?;
            let duration_ms = self.capture_duration.duration.as_millis() as u64;
            let captured = handle
                .op(CAPTURE, json!({ "duration_ms": duration_ms }), limit)
                .await
                .map_err(|e| prefixed("Failed to start DogStatsD capture: ", e))?;
            let path = captured
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| HandleError::Harness(format!("{} answered without a path", CAPTURE)))?;

            for (index, payload) in self.payloads.iter().enumerate() {
                if let (Some(interval), true) = (&self.payload_interval, index > 0) {
                    sleep(interval.duration).await;
                }
                handle
                    .send(&self.endpoint, Bytes::from(payload.clone()), limit)
                    .await
                    .map_err(|e| prefixed("Failed to send DogStatsD traffic for capture: ", e))?;
            }

            // The capture writer finishes the file only after the capture's duration.
            sleep(self.capture_duration.duration).await;

            let stats_args = json!({ "duration_secs": self.stats_duration.duration.as_secs() });
            let replay_args = json!({ "path": path });
            let deadline = Instant::now() + limit;
            let mut rounds = Rounds::default();
            loop {
                let (stats, replay) = tokio::join!(
                    handle.op(STATS, stats_args.clone(), limit),
                    handle.op(REPLAY, replay_args.clone(), limit)
                );
                match replay {
                    Ok(_) => match stats {
                        Ok(answer) => {
                            let missing = self.missing(&answer)?;
                            if missing.is_empty() {
                                let message = format!(
                                    "Replayed a DogStatsD capture of '{}', and its statistics hold every expected metric.",
                                    self.on
                                );
                                return Ok(StepReport {
                                    status: StepStatus::Passed,
                                    message,
                                });
                            }
                            rounds.replayed(missing);
                        }
                        Err(error) => return Ok(rounds.stats_failed(error)),
                    },
                    Err(error) => rounds.replay_failed(error),
                }

                if Instant::now() >= deadline {
                    return Ok(rounds.deadline_passed());
                }
                sleep(ROUND_PAUSE).await;
            }
        };
        ran.await.unwrap_or_else(stopped)
    }
}

#[cfg(test)]
mod tests {
    use super::super::scripted::{observation, run, Scripted, CAPTURE_FILE, REPLAY_FILE, STATS_FILE};
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn missing_metrics_after_a_replay_fail_the_step() {
        let fields = "{on: app, endpoint: statsd, payloads: ['b:1|c'], capture_duration: 1s, stats_duration: 1s, \
                      expected_metrics: [b], timeout: 1s}";
        let scripted = Scripted {
            files: [
                (CAPTURE_FILE, Ok(br#"{"path": "/c"}"#.to_vec())),
                (REPLAY_FILE, Ok(b"{}".to_vec())),
                (STATS_FILE, Ok(br#"{"metrics": ["a"]}"#.to_vec())),
            ]
            .into(),
            exit: Some((0, "")),
            ..Scripted::default()
        };
        let report = run(&DogstatsdReplayFactory, fields, &scripted, &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert!(
            report
                .message
                .ends_with("DogStatsD replay statistics did not contain expected metric(s): b"),
            "{}",
            report.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_replay_that_fails_every_round_reports_its_error_and_the_rounds() {
        let fields = "{on: app, endpoint: statsd, payloads: ['b:1|c'], capture_duration: 1s, stats_duration: 1s, \
                      expected_metrics: [b], timeout: 1s}";
        let scripted = Scripted {
            files: [
                (CAPTURE_FILE, Ok(br#"{"path": "/c"}"#.to_vec())),
                (
                    REPLAY_FILE,
                    Err(HandleError::Software("replay exited with code 1".to_string())),
                ),
                (STATS_FILE, Ok(br#"{"metrics": []}"#.to_vec())),
            ]
            .into(),
            exit: Some((0, "")),
            ..Scripted::default()
        };
        let report = run(&DogstatsdReplayFactory, fields, &scripted, &observation()).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        let (counts, first) = report
            .message
            .split_once('\n')
            .expect("the report has more than one line");
        let rounds = counts
            .strip_prefix("Failed to replay DogStatsD capture in ")
            .and_then(|rest| rest.strip_suffix(" round(s)."))
            .and_then(|rest| rest.split_once(" of "))
            .unwrap_or_else(|| panic!("unexpected first line: {}", counts));
        assert_eq!(rounds.0, rounds.1, "{}", report.message);
        assert!(rounds.0.parse::<usize>().unwrap() > 1, "{}", report.message);
        // Every round failed the same way, so the report gives the error once.
        assert_eq!(first, "Round 1: replay exited with code 1");
    }

    #[test]
    fn the_report_keeps_the_first_replay_error_when_later_rounds_differ() {
        let mut rounds = Rounds::default();
        rounds.replay_failed(HandleError::Software("exited with code 1: session failed".to_string()));
        rounds.replay_failed(HandleError::Software(
            "exited with code 1: already in progress".to_string(),
        ));
        rounds.replay_failed(HandleError::Software(
            "exited with code 1: already in progress".to_string(),
        ));
        rounds.replayed(vec!["b".to_string()]);
        rounds.replay_failed(HandleError::Harness("the participant has exited".to_string()));

        let report = rounds.deadline_passed();
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert_eq!(
            report.message,
            "Failed to replay DogStatsD capture in 4 of 5 round(s).\n\
             Round 1: exited with code 1: session failed\n\
             Round 5: the participant has exited\n\
             DogStatsD replay statistics did not contain expected metric(s): b (round 4, the last replay that exited 0)"
        );
    }

    #[test]
    fn the_report_summarizes_every_failure_before_any_output() {
        let mut rounds = Rounds::default();
        rounds.replay_failed(HandleError::Software(
            "exited with code 1: session failed\nstandard output:\nround 1 progress".to_string(),
        ));
        rounds.replay_failed(HandleError::Software(
            "exited with code 1: already in progress\nstandard output:\nround 2 progress".to_string(),
        ));
        rounds.replay_failed(HandleError::Software(
            "exited with code 1: already in progress\nstandard output:\nround 3 progress".to_string(),
        ));

        // Round 3 fails like round 2, so its error is the last one, and its output is the one shown.
        assert_eq!(
            rounds.deadline_passed().message,
            "Failed to replay DogStatsD capture in 3 of 3 round(s).\n\
             Round 1: exited with code 1: session failed\n\
             Round 3: exited with code 1: already in progress\n\
             Round 1 output:\nstandard output:\nround 1 progress\n\
             Round 3 output:\nstandard output:\nround 3 progress"
        );
    }

    #[test]
    fn replays_that_never_reach_adp_leave_the_step_errored() {
        let mut rounds = Rounds::default();
        rounds.replay_failed(HandleError::Harness("adp cannot run".to_string()));

        let report = rounds.deadline_passed();
        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert_eq!(
            report.message,
            "Failed to replay DogStatsD capture in 1 of 1 round(s).\nRound 1: adp cannot run"
        );
    }

    #[test]
    fn a_statistics_harness_error_after_a_replay_keeps_the_step_failed() {
        // A harness error from the statistics run does not override the missing metrics of an earlier replay, so the
        // step stays `failed`.
        let harness_error = || HandleError::Harness("Docker API failed.".to_string());

        let mut after_replay = Rounds::default();
        after_replay.replayed(vec!["replay.requests".to_string()]);
        let report = after_replay.stats_failed(harness_error());
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);
        assert_eq!(
            report.message,
            "Failed to collect DogStatsD replay statistics: Docker API failed.\n\
             Earlier rounds: DogStatsD replay statistics did not contain expected metric(s): replay.requests"
        );

        let report = Rounds::default().stats_failed(harness_error());
        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert_eq!(
            report.message,
            "Failed to collect DogStatsD replay statistics: Docker API failed."
        );
    }
}
