//! `dogstatsd_replay`: captures DogStatsD traffic, replays the capture, and checks the statistics.
//!
//! The step replays the capture in rounds until its timeout. Each round starts a statistics collection, waits until
//! ADP logs that the collection started, and only then starts the replay. The report lists every round with its timing
//! and why it failed.
//!
//! The replay keeps the captured timing, so the window must also last until the last replayed packet. The collection
//! cannot start before its command, so a window that lasts from the start of the command to the end of the replay
//! holds the whole replay. The step sizes each window from the timing of the rounds before it. For the first round, it
//! uses the timing of the capture command and the sends. The window is never shorter than `stats_duration`.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};

use super::log::{Output, Pattern};
use super::{stopped, POLL};
use crate::core::case::Timeout;
use crate::core::handle::{Handle, HandleError};
use crate::core::record::StepStatus;
use crate::core::step::{EndpointOperation, Need, Step, StepContext, StepFactory, StepFields, StepPurpose, StepReport};

/// The operations the step runs.
const CAPTURE: &str = "dogstatsd_capture";
const REPLAY: &str = "dogstatsd_replay";
const STATS: &str = "dogstatsd_stats";

/// The message that ADP's `dsd_stats` destination logs when a statistics collection starts.
const STATS_STARTED: &str = "Started DogStatsD statistics collection.";

/// How long the statistics window lasts past the end of the replay. ADP's DogStatsD source flushes events every 100
/// ms.
const WINDOW_MARGIN: Duration = Duration::from_millis(500);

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
/// `payload_interval` between payloads if that is set. The capture lasts `capture_duration`. Then, until `timeout`,
/// each round collects statistics for at least `stats_duration`, and replays the capture once ADP logs that the
/// collection started. Passes once the statistics of a round hold every one of `expected_metrics`.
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

/// The timing of a round, as the step measures it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Timing {
    /// From the start of the statistics command until the step saw that the collection started.
    opened: Duration,
    /// How long the replay command ran.
    replayed: Duration,
}

impl Timing {
    /// This estimate, with what `round` measured. A replay that failed does not show how long the capture takes to
    /// replay, so the estimate keeps its replay time.
    fn updated(self, round: &Round) -> Self {
        match (round.timing, &round.miss) {
            (None, _) => self,
            (Some(measured), Some(Miss::Replay(_))) => Self {
                opened: measured.opened,
                ..self
            },
            (Some(measured), _) => measured,
        }
    }
}

/// Why a round did not pass.
#[derive(Debug)]
enum Miss {
    /// The statistics command ended before the step saw that the collection started, so no replay ran.
    NotStarted,
    /// The replay command failed.
    Replay(HandleError),
    /// The statistics did not contain these expected metrics.
    Lacking(Vec<String>),
}

/// One round of statistics and replay.
#[derive(Debug)]
struct Round {
    /// The statistics window, in seconds.
    window_secs: u64,
    /// The round's timing, if its replay ran.
    timing: Option<Timing>,
    /// Why the round did not pass, or `None` if it passed.
    miss: Option<Miss>,
}

impl Round {
    /// Returns `true` if ADP, and not the harness, made the round fail.
    fn adp_failed(&self) -> bool {
        matches!(
            self.miss,
            Some(Miss::NotStarted | Miss::Lacking(_) | Miss::Replay(HandleError::Software(_)))
        )
    }

    /// Returns `true` if the replay can have sent a packet after the window ended.
    fn outlasted(&self) -> bool {
        self.timing
            .is_some_and(|timing| window_secs(Duration::ZERO, timing) > self.window_secs)
    }
}

/// The round's number, window, timing, and outcome, on one line.
struct Described<'a>(usize, &'a Round);

impl fmt::Display for Described<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(number, round) = self;
        write!(f, "Round {} ({}s window", number, round.window_secs)?;
        if let Some(timing) = round.timing {
            write!(
                f,
                ", collection seen after {:.2?}, replay took {:.2?}",
                timing.opened, timing.replayed
            )?;
            if round.outlasted() {
                write!(f, ", which can outlast the window")?;
            }
        }
        write!(f, "): ")?;
        match &round.miss {
            None => write!(f, "passed."),
            Some(Miss::NotStarted) => write!(
                f,
                "the statistics command ended before the step saw ADP log that the collection started."
            ),
            Some(Miss::Replay(HandleError::Harness(message) | HandleError::Software(message))) => {
                write!(f, "the replay failed: {}", message)
            }
            Some(Miss::Lacking(metrics)) => write!(f, "the statistics lack {}.", metrics.join(", ")),
        }
    }
}

/// Each round on its own line, after a newline.
fn listed(rounds: &[Round]) -> String {
    rounds
        .iter()
        .enumerate()
        .map(|(index, round)| format!("\n{}", Described(index + 1, round)))
        .collect()
}

/// The statistics window, in whole seconds, for a round with `timing`: long enough for the whole replay, and at least
/// `floor`.
fn window_secs(floor: Duration, timing: Timing) -> u64 {
    let needed = timing
        .opened
        .saturating_add(timing.replayed)
        .saturating_add(WINDOW_MARGIN);
    let secs = needed.as_secs().saturating_add(u64::from(needed.subsec_nanos() != 0));
    secs.max(floor.as_secs())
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

    /// Runs one round: starts a statistics collection of `window_secs`, and replays the capture once ADP logs that the
    /// collection started.
    async fn round(
        &self, handle: &Handle<'_>, window_secs: u64, replay_args: &Value, limit: Duration,
    ) -> Result<Round, HandleError> {
        let stats_failed = |e| prefixed("Failed to collect DogStatsD replay statistics: ", e);
        let started = Pattern::Text(STATS_STARTED.to_string());
        let mut output = Output::from_now(handle, None)?;
        let began = Instant::now();
        let stats = handle.op(STATS, json!({ "duration_secs": window_secs }), limit);
        tokio::pin!(stats);
        let opened = loop {
            if output.find(handle, &started).is_some() {
                break began.elapsed();
            }
            tokio::select! {
                answer = &mut stats => {
                    answer.map_err(stats_failed)?;
                    output.whole(handle)?;
                    return Ok(Round {
                        window_secs,
                        timing: None,
                        miss: Some(Miss::NotStarted),
                    });
                }
                _ = sleep(POLL) => {}
            }
        };

        let replayed = async {
            let replay_began = Instant::now();
            let replay = handle.op(REPLAY, replay_args.clone(), limit).await;
            (replay, replay_began.elapsed())
        };
        let (stats, (replay, replayed)) = tokio::join!(&mut stats, replayed);
        let miss = match replay {
            Err(error) => Some(Miss::Replay(error)),
            Ok(_) => {
                let lacking = self.missing(&stats.map_err(stats_failed)?)?;
                (!lacking.is_empty()).then_some(Miss::Lacking(lacking))
            }
        };
        Ok(Round {
            window_secs,
            timing: Some(Timing { opened, replayed }),
            miss,
        })
    }

    /// The report of a round that did not finish. An earlier round that ADP failed keeps the step `failed`, even when
    /// the error is the harness's.
    fn ended(&self, error: HandleError, rounds: &[Round]) -> StepReport {
        let mut report = match (error, rounds.iter().any(Round::adp_failed)) {
            (HandleError::Software(message), _) | (HandleError::Harness(message), true) => StepReport {
                status: StepStatus::Failed,
                message,
            },
            (error, false) => stopped(error),
        };
        report.message.push_str(&listed(rounds));
        report
    }

    /// The report once the timeout passes with no round that passed. The last round's miss leads the message.
    fn timed_out(&self, rounds: &[Round]) -> StepReport {
        let status = if rounds.iter().any(Round::adp_failed) {
            StepStatus::Failed
        } else {
            StepStatus::Errored
        };
        let headline = match rounds.last().and_then(|round| round.miss.as_ref()) {
            Some(Miss::Replay(HandleError::Harness(message) | HandleError::Software(message))) => {
                format!("Failed to replay DogStatsD capture: {}", message)
            }
            Some(Miss::Lacking(metrics)) => format!(
                "DogStatsD replay statistics did not contain expected metric(s): {}",
                metrics.join(", ")
            ),
            Some(Miss::NotStarted) | None => {
                "The statistics command ended before the step saw ADP log that the DogStatsD statistics collection \
                 started."
                    .to_string()
            }
        };
        StepReport {
            status,
            message: format!("{}{}", headline, listed(rounds)),
        }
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

    /// One timeout for the capture, one for each payload's send, and three for the rounds: the last round can start
    /// just before the deadline, and its replay can start just before its statistics command ends. Then the capture's
    /// duration, the waits between payloads and the pause between rounds.
    fn budget(&self) -> Duration {
        let sends = u32::try_from(self.payloads.len()).unwrap_or(u32::MAX);
        let waits = sends.saturating_sub(1);
        let interval = self
            .payload_interval
            .as_ref()
            .map_or(Duration::ZERO, |interval| interval.duration);
        self.timeout.duration.saturating_mul(sends.saturating_add(4))
            + interval.saturating_mul(waits)
            + self.capture_duration.duration
            + ROUND_PAUSE
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        let limit = self.timeout.duration;
        let ran = async {
            let handle = cx.handle(&self.on)?;
            let duration_ms = self.capture_duration.duration.as_millis() as u64;
            let capture_began = Instant::now();
            let captured = handle
                .op(CAPTURE, json!({ "duration_ms": duration_ms }), limit)
                .await
                .map_err(|e| prefixed("Failed to start DogStatsD capture: ", e))?;
            let capture_took = capture_began.elapsed();
            let path = captured
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| HandleError::Harness(format!("{} answered without a path", CAPTURE)))?;

            let sends_began = Instant::now();
            for (index, payload) in self.payloads.iter().enumerate() {
                if let (Some(interval), true) = (&self.payload_interval, index > 0) {
                    sleep(interval.duration).await;
                }
                handle
                    .send(&self.endpoint, Bytes::from(payload.clone()), limit)
                    .await
                    .map_err(|e| prefixed("Failed to send DogStatsD traffic for capture: ", e))?;
            }
            let sends_took = sends_began.elapsed();

            // The capture writer finishes the file only after the capture's duration. ADP gives no signal when it is
            // done.
            sleep(self.capture_duration.duration).await;

            // Until a round measures the replay, the step estimates it from the capture command and the sends.
            let mut timing = Timing {
                opened: capture_took,
                replayed: capture_took.saturating_add(sends_took),
            };
            let replay_args = json!({ "path": path });
            let deadline = Instant::now() + limit;
            let mut rounds = Vec::new();
            loop {
                let window = window_secs(self.stats_duration.duration, timing);
                let round = match self.round(handle, window, &replay_args, limit).await {
                    Ok(round) => round,
                    Err(error) => return Ok(self.ended(error, &rounds)),
                };
                timing = timing.updated(&round);
                let passed = round.miss.is_none();
                rounds.push(round);
                if passed {
                    let message = format!(
                        "Replayed a DogStatsD capture of '{}' in round {}, and its statistics hold every expected \
                         metric.{}",
                        self.on,
                        rounds.len(),
                        listed(&rounds)
                    );
                    return Ok(StepReport {
                        status: StepStatus::Passed,
                        message,
                    });
                }
                if Instant::now() >= deadline {
                    return Ok(self.timed_out(&rounds));
                }
                sleep(ROUND_PAUSE).await;
            }
        };
        ran.await.unwrap_or_else(stopped)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::io::AsyncWrite;

    use super::super::scripted::{observation, run, Scripted, CAPTURE_FILE, REPLAY_FILE, STATS_FILE};
    use super::*;
    use crate::core::backend::{Exec, Realized};
    use crate::core::observe::Observation;

    /// `app` as ADP: each statistics command answers after `window`, and ADP logs the start of its collection
    /// `logs_start` after the command starts, if at all. The first `failed_replays` replays fail.
    #[derive(Debug)]
    struct Collecting {
        scripted: Scripted,
        observation: Observation,
        logs_start: Option<Duration>,
        window: Duration,
        failed_replays: Mutex<usize>,
        /// When ADP logged each start, and when each replay started.
        logged: Mutex<Vec<Instant>>,
        replayed: Mutex<Vec<Instant>>,
    }

    impl Collecting {
        fn new(stats: &'static [u8], observation: &Observation) -> Self {
            Self {
                scripted: Scripted {
                    files: [
                        (CAPTURE_FILE, Ok(br#"{"path": "/c"}"#.to_vec())),
                        (REPLAY_FILE, Ok(b"{}".to_vec())),
                        (STATS_FILE, Ok(stats.to_vec())),
                    ]
                    .into(),
                    exit: Some((0, "")),
                },
                observation: observation.clone(),
                logs_start: Some(Duration::from_millis(250)),
                window: Duration::from_secs(1),
                failed_replays: Mutex::new(0),
                logged: Mutex::new(Vec::new()),
                replayed: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl Realized for Collecting {
        async fn exec(
            &self, exec: Exec, stdout: &mut (dyn AsyncWrite + Send + Unpin),
            stderr: &mut (dyn AsyncWrite + Send + Unpin), deadline: Instant,
        ) -> Result<i64, HandleError> {
            self.scripted.exec(exec, stdout, stderr, deadline).await
        }

        async fn has_exited(&self) -> bool {
            false
        }

        async fn read_file(&self, path: &str, deadline: Instant) -> Result<Option<Vec<u8>>, HandleError> {
            if path == STATS_FILE {
                let logs_start = self.logs_start.unwrap_or(self.window);
                sleep(logs_start).await;
                if self.logs_start.is_some() {
                    self.logged.lock().unwrap().push(Instant::now());
                    self.observation
                        .line("main", format!("INFO dsd_stats: {} duration_secs=1", STATS_STARTED));
                }
                sleep(self.window.saturating_sub(logs_start)).await;
            }
            if path == REPLAY_FILE {
                self.replayed.lock().unwrap().push(Instant::now());
                let mut failed_replays = self.failed_replays.lock().unwrap();
                if *failed_replays > 0 {
                    *failed_replays -= 1;
                    return Err(HandleError::Software(
                        "agent-data-plane dogstatsd replay exited with code 1".to_string(),
                    ));
                }
            }
            self.scripted.read_file(path, deadline).await
        }

        fn host_port(&self, endpoint: &str) -> Option<u16> {
            self.scripted.host_port(endpoint)
        }
    }

    const FIELDS: &str = "{on: app, endpoint: statsd, payloads: ['b:1|c'], capture_duration: 1s, stats_duration: 1s, \
                          expected_metrics: [b], timeout: 2s}";

    #[tokio::test(start_paused = true)]
    async fn the_replay_starts_once_adp_logs_that_the_collection_started() {
        let observation = observation();
        let collecting = Collecting::new(br#"{"metrics": ["b"]}"#, &observation);
        let report = run(&DogstatsdReplayFactory, FIELDS, &collecting, &observation).await;
        assert_eq!(report.status, StepStatus::Passed, "{}", report.message);

        let logged = collecting.logged.lock().unwrap();
        let replayed = collecting.replayed.lock().unwrap();
        assert_eq!((logged.len(), replayed.len()), (1, 1), "{}", report.message);
        assert!(replayed[0] >= logged[0], "{}", report.message);
        let mut lines = report.message.lines();
        assert_eq!(
            lines.next(),
            Some("Replayed a DogStatsD capture of 'app' in round 1, and its statistics hold every expected metric.")
        );
        let round = lines.next().unwrap();
        assert!(
            round.starts_with("Round 1 (1s window, collection seen after ") && round.ends_with("): passed."),
            "{}",
            report.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_round_leads_the_report_and_every_round_is_listed() {
        // The first replay fails, and the later ones reach ADP, so the report names the missing metric and not the
        // first replay's error.
        let observation = observation();
        let collecting = Collecting::new(br#"{"metrics": ["a"]}"#, &observation);
        *collecting.failed_replays.lock().unwrap() = 1;
        let report = run(&DogstatsdReplayFactory, FIELDS, &collecting, &observation).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);

        let lines: Vec<&str> = report.message.lines().collect();
        assert_eq!(
            lines[0], "DogStatsD replay statistics did not contain expected metric(s): b",
            "{}",
            report.message
        );
        assert!(lines.len() >= 3, "{}", report.message);
        assert!(
            lines[1].starts_with("Round 1 (1s window, collection seen after ")
                && lines[1].ends_with("): the replay failed: agent-data-plane dogstatsd replay exited with code 1"),
            "{}",
            report.message
        );
        assert!(
            lines[2..]
                .iter()
                .all(|line| line.ends_with("): the statistics lack b.")),
            "{}",
            report.message
        );
    }

    #[tokio::test(start_paused = true)]
    async fn no_replay_runs_until_adp_logs_that_the_collection_started() {
        let observation = observation();
        let mut collecting = Collecting::new(br#"{"metrics": ["b"]}"#, &observation);
        collecting.logs_start = None;
        let report = run(&DogstatsdReplayFactory, FIELDS, &collecting, &observation).await;
        assert_eq!(report.status, StepStatus::Failed, "{}", report.message);

        assert!(collecting.replayed.lock().unwrap().is_empty(), "{}", report.message);
        let mut lines = report.message.lines();
        assert_eq!(
            lines.next(),
            Some(
                "The statistics command ended before the step saw ADP log that the DogStatsD statistics collection \
                 started."
            )
        );
        assert_eq!(
            lines.next(),
            Some(
                "Round 1 (1s window): the statistics command ended before the step saw ADP log that the collection \
                 started."
            )
        );
    }

    #[test]
    fn a_statistics_harness_error_after_a_round_that_adp_failed_keeps_the_step_failed() {
        let step: DogstatsdReplay = serde_saphyr::from_str(
            "{on: app, endpoint: statsd, payloads: ['b:1|c'], capture_duration: 1s, stats_duration: 1s, \
             expected_metrics: [replay.requests], timeout: 5s}",
        )
        .unwrap();
        let harness_error = || HandleError::Harness("Docker API failed.".to_string());
        let lacking = Round {
            window_secs: 3,
            timing: Some(Timing {
                opened: Duration::from_millis(400),
                replayed: Duration::from_millis(1500),
            }),
            miss: Some(Miss::Lacking(vec!["replay.requests".to_string()])),
        };

        let after_round = step.ended(harness_error(), &[lacking]);
        assert_eq!(after_round.status, StepStatus::Failed, "{}", after_round.message);
        assert_eq!(
            after_round.message,
            "Docker API failed.\nRound 1 (3s window, collection seen after 400.00ms, replay took 1.50s): the \
             statistics lack replay.requests."
        );

        let before_round = step.ended(harness_error(), &[]);
        assert_eq!(before_round.status, StepStatus::Errored, "{}", before_round.message);
        assert_eq!(before_round.message, "Docker API failed.");
    }

    #[test]
    fn the_window_holds_the_whole_replay_and_never_falls_below_the_floor() {
        let timing = |opened, replayed| Timing {
            opened: Duration::from_millis(opened),
            replayed: Duration::from_millis(replayed),
        };
        let floor = Duration::from_secs(3);
        assert_eq!(window_secs(floor, timing(300, 1200)), 3);
        assert_eq!(window_secs(floor, timing(900, 2100)), 4);
        // A window of whole seconds is not rounded up.
        assert_eq!(window_secs(Duration::ZERO, timing(250, 250)), 1);
        assert_eq!(window_secs(Duration::ZERO, timing(250, 251)), 2);
        let longest = Timing {
            opened: Duration::MAX,
            replayed: Duration::MAX,
        };
        assert_eq!(window_secs(floor, longest), u64::MAX);
    }

    #[test]
    fn the_estimate_takes_the_replay_time_only_from_a_replay_that_succeeded() {
        let timing = |opened, replayed| Timing {
            opened: Duration::from_millis(opened),
            replayed: Duration::from_millis(replayed),
        };
        let round = |timing, miss| Round {
            window_secs: 3,
            timing,
            miss,
        };
        let estimate = timing(300, 1300);
        let lacking = || Some(Miss::Lacking(vec!["b".to_string()]));
        let failed = || Some(Miss::Replay(HandleError::Software("exited with code 1".to_string())));

        assert_eq!(
            estimate.updated(&round(Some(timing(400, 1500)), lacking())),
            timing(400, 1500)
        );
        assert_eq!(
            estimate.updated(&round(Some(timing(400, 100)), failed())),
            timing(400, 1300)
        );
        assert_eq!(estimate.updated(&round(None, Some(Miss::NotStarted))), estimate);
    }

    #[test]
    fn rounds_that_only_the_harness_failed_leave_the_step_errored() {
        let step: DogstatsdReplay = serde_saphyr::from_str(FIELDS).unwrap();
        let harness_failed = Round {
            window_secs: 3,
            timing: Some(Timing {
                opened: Duration::from_millis(400),
                replayed: Duration::from_millis(100),
            }),
            miss: Some(Miss::Replay(HandleError::Harness("Docker API failed.".to_string()))),
        };

        let report = step.timed_out(&[harness_failed]);
        assert_eq!(report.status, StepStatus::Errored, "{}", report.message);
        assert_eq!(
            report.message,
            "Failed to replay DogStatsD capture: Docker API failed.\nRound 1 (3s window, collection seen after \
             400.00ms, replay took 100.00ms): the replay failed: Docker API failed."
        );
    }

    #[test]
    fn a_round_whose_replay_can_outlast_its_window_says_so() {
        let round = Round {
            window_secs: 3,
            timing: Some(Timing {
                opened: Duration::from_secs(1),
                replayed: Duration::from_secs(2),
            }),
            miss: Some(Miss::Lacking(vec!["b".to_string()])),
        };
        assert_eq!(
            Described(2, &round).to_string(),
            "Round 2 (3s window, collection seen after 1.00s, replay took 2.00s, which can outlast the window): the \
             statistics lack b."
        );
    }
}
