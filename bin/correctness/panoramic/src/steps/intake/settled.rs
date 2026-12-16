//! `intake_settled`: an intake holds everything that one sender will send it, so a `compare` that reads the intake once
//! sees all of it.
//!
//! ```yaml
//! - parallel:
//!     - {step: intake_settled, on: intake-adp, telemetry: dogstatsd, sender: adp, timeout: 2m}
//!     - {step: intake_settled, on: intake-agent, telemetry: dogstatsd, sender: agent, timeout: 2m}
//! - {step: compare, telemetry: metrics, comparison: intake-adp, baseline: intake-agent}
//! ```
//!
//! - `on`: a `datadog-intake` participant. The step reads its `api` endpoint, as `intake_from` does, so the participant
//!   needs no operation for it.
//! - `sender`: `adp`, `agent` or `trace-agent`, with the same `User-Agent` prefixes as `intake_from`. Requests of other
//!   senders to the same intake do not change the wait.
//! - `telemetry`: what the software of the sender does with what it received before it sends it, which picks the rule
//!   below: `dogstatsd`, `otlp_metrics`, `logs`, `spans` or `traces`.
//! - `timeout`: how long the step may take before it fails because the sender keeps sending. It must cover the wait of
//!   the rule when nothing is slow.
//!
//! The step starts when the load has finished sending, which the case shows with `log_contains` on the load. The rules:
//!
//! - `dogstatsd`: DogStatsD metrics, events and service checks, and forwarded DogStatsD packets. Both sides aggregate
//!   metrics into buckets and flush the closed buckets on a ticker. The Agent sends DogStatsD events and service checks
//!   on the same flush. At [`MARK`], the step notes the latest request on the metrics route. The next metrics request
//!   of the sender that carries a metric that is not internal telemetry, which `compare` drops too, is the flush that
//!   follows the last bucket. Then the step waits until the sender has sent no metrics, events or service checks
//!   request for [`AFTER_FLUSH`]. If no flush comes within [`NO_FLUSH`] of the mark, the last bucket went out before
//!   the mark, and the step waits only for the same [`AFTER_FLUSH`] with no request on those routes. A request that
//!   carries only internal telemetry, such as the liveness metric of ADP, is not a flush. This path also covers a flush
//!   that is later than [`NO_FLUSH`] allows, so a slow side can pass it with a partial snapshot, and `compare` then
//!   fails.
//! - `otlp_metrics`, `logs` and `spans`: neither side aggregates these. The step waits until the sender has sent no
//!   request on the route for a quiet window. `spans` is for a case whose `compare` reads no trace statistics.
//! - `traces`: spans and trace statistics. Neither side sends anything that shows that its last statistics bucket has
//!   gone out, and a flush with no statistics sends no request. So the step waits as for `spans`, and also for
//!   [`TRACE_STATS_WAIT`] from its start, and then until the sender has sent no trace statistics request for
//!   [`AFTER_TRACE_STATS`] after that.
//!
//! A quiet window starts at the start of its wait, or at the end of the first read if that read shows a request of the
//! sender, and starts again whenever a read shows a new request of the sender. Every request of the sender counts, also
//! one that carries only internal telemetry. A heartbeat comes every 15 seconds at most, which is longer than every
//! window, so it can make the wait longer, and never shorter. A side that is slow keeps sending, and the step waits for
//! it until `timeout`, except for a late DogStatsD flush as above.
//!
//! When the wait ends, the step fails unless the intake holds at least one request of the sender on the routes of the
//! rule, and for `traces` on both routes. This catches a wrong `sender`, which would otherwise end a quiet window at
//! once.
//!
//! The step reads `/requests/latest`, which answers the latest `seq` of each route and `User-Agent`, every
//! [`POLL_INTERVAL`]. While it looks for a DogStatsD flush, it reads `/metrics/dump_requests?after=<seq>` instead. It
//! measures time with the clock of the runner and orders requests by their `seq`, so it never compares the clocks of the
//! runner and the intake. A read that fails is tried again at the next poll, and the last read must work. A wait ends
//! only with a read that starts after the wait ends, because a read can miss a request that the intake stores while the
//! read is in flight.
//!
//! The rules are what the code of the senders does today. A sender that starts to hold data longer ends the wait early,
//! as a fixed wait would. ADP holds the trace statistics of a container with no `kube_` tag for up to 12 seconds, so a
//! case that sends spans with a container ID needs a longer wait than `traces` gives.

use std::collections::BTreeMap;
use std::future::Future;
use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use stele::{IntakeRequest, LatestRequest, Metric, RequestRoute};
use tokio::time::{sleep_until, Instant};

use super::sender::{read, Sender, API};
use crate::core::case::Timeout;
use crate::core::handle::HandleError;
use crate::core::probe::{POLL_INTERVAL, PROBE_TIMEOUT};
use crate::core::record::StepStatus;
use crate::core::step::{EndpointOperation, Need, Step, StepContext, StepFactory, StepFields, StepReport};
use crate::steps::analysis::is_internal_telemetry_name;
use crate::steps::stopped;

/// The width of a DogStatsD aggregation bucket on both sides: fixed in the Agent
/// (<https://github.com/DataDog/datadog-agent/blob/7006cd5c966917ff45cc8278ea0d7d4a80e82e5b/pkg/aggregator/aggregator.go#L44-L45>),
/// and the default of ADP (`lib/agent-data-plane-config/src/defaults.rs`).
const BUCKET_WIDTH: Duration = Duration::from_secs(10);

/// When the step notes the metrics route, from its start.
///
/// The bucket of the last sample has closed by [`BUCKET_WIDTH`]. A tick before it closed flushes only the buckets that
/// closed earlier, and the encoder of ADP sends the partial payload of a flush up to 2 seconds after its first item
/// (`DEFAULT_ENCODER_FLUSH_TIMEOUT`). So that payload can land up to 2 seconds after the last bucket closed. The mark is
/// [`BUCKET_WIDTH`], those 2 seconds, and 1 second to spare, so that a request after the mark that carries load metrics
/// comes from a tick at or after the close of the last bucket.
const MARK: Duration = Duration::from_secs(13);

/// How long after [`MARK`] a DogStatsD flush can come: the flush interval of 15 seconds of both sides, the 2 seconds of
/// the encoder of ADP, and 3 seconds to spare.
const NO_FLUSH: Duration = Duration::from_secs(20);

/// The quiet window after a DogStatsD flush, for the partial payload of ADP and the events and service checks that the
/// Agent sends after the series
/// (<https://github.com/DataDog/datadog-agent/blob/7006cd5c966917ff45cc8278ea0d7d4a80e82e5b/pkg/aggregator/aggregator.go#L840-L851>).
const AFTER_FLUSH: Duration = Duration::from_secs(3);

/// How long the sender holds the last batch of OTLP metrics, spans, or logs before it sends it. The batch processor of
/// the serializer exporter of the Agent (`otlp_config.metrics.batch`, `comp/otelcol/otlp/map_provider.go`) holds the
/// last batch until its `flush_timeout`, which the OTLP metrics cases set to 5 seconds. The trace-agent writes spans
/// every 5 seconds
/// (<https://github.com/DataDog/datadog-agent/blob/7006cd5c966917ff45cc8278ea0d7d4a80e82e5b/pkg/trace/writer/trace.go#L121>),
/// and the logs agent waits up to 5 seconds to fill a batch (`logs_config.batch_wait`).
const BATCH_DELAY: Duration = Duration::from_secs(5);

/// The quiet window of OTLP metrics: [`BATCH_DELAY`] and 3 seconds to spare.
const OTLP_METRICS_QUIET: Duration = Duration::from_secs(BATCH_DELAY.as_secs() + 3);

/// The quiet window of spans and logs: [`BATCH_DELAY`] and 3 seconds to spare.
const SPANS_AND_LOGS_QUIET: Duration = Duration::from_secs(BATCH_DELAY.as_secs() + 3);

/// When the last trace statistics bucket has gone out, from the start of the step: 30 seconds for the bucket to flush
/// (`lib/saluki-components/src/transforms/apm_stats/span_concentrator.rs` for ADP), 2 seconds for the stats encoder of
/// ADP, and 3 seconds to spare. The trace-agent keeps 2 buckets of 10 seconds and flushes on a 10 second ticker, so a
/// bucket goes out up to 30 seconds after it opens, and its stats writer sends it at once
/// (<https://github.com/DataDog/datadog-agent/blob/b2a1cccd135a38a470a0247f4b29995361ce4432/pkg/trace/stats/span_concentrator.go#L641>,
/// <https://github.com/DataDog/datadog-agent/blob/b2a1cccd135a38a470a0247f4b29995361ce4432/pkg/trace/stats/concentrator.go#L126>,
/// <https://github.com/DataDog/datadog-agent/blob/b2a1cccd135a38a470a0247f4b29995361ce4432/pkg/trace/writer/stats.go#L161-L174>).
const TRACE_STATS_WAIT: Duration = Duration::from_secs(35);

/// The quiet window of trace statistics after [`TRACE_STATS_WAIT`], for a payload that is still on its way.
const AFTER_TRACE_STATS: Duration = Duration::from_secs(3);

/// Time that `timeout` keeps for the reads and the poll scheduling of the step, which the waits above do not count.
const READ_SLACK: Duration = Duration::from_secs(2);

/// The route of the intake that answers the latest request of each route and `User-Agent`.
const LATEST: &str = "/requests/latest";

/// The route of the intake that answers the metrics requests.
const METRICS_REQUESTS: &str = "/metrics/dump_requests";

/// The routes of the requests that a DogStatsD flush sends.
const DOGSTATSD_ROUTES: [RequestRoute; 3] = [RequestRoute::Metrics, RequestRoute::Events, RequestRoute::ServiceChecks];

pub(crate) struct IntakeSettledFactory;

impl StepFactory for IntakeSettledFactory {
    fn name(&self) -> &'static str {
        "intake_settled"
    }

    fn build(&self, fields: &StepFields) -> Result<Box<dyn Step>, String> {
        Ok(Box::new(IntakeSettled::new(fields.decode()?)?))
    }
}

/// What the software of the sender does before it sends, which picks how the step waits.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Telemetry {
    Dogstatsd,
    OtlpMetrics,
    Logs,
    Spans,
    Traces,
}

impl Telemetry {
    /// How long the step waits when nothing is slow, which `timeout` must cover. The read that ends a wait can start up
    /// to one [`POLL_INTERVAL`] after the wait ends, and [`READ_SLACK`] covers the reads themselves. For OTLP metrics,
    /// logs, and spans, the last batch can arrive [`BATCH_DELAY`] after the step starts, and then the quiet window must
    /// pass. For `dogstatsd`, the longest wait is the one that finds no flush.
    fn least_timeout(self) -> Duration {
        POLL_INTERVAL
            + READ_SLACK
            + match self {
                Self::Dogstatsd => MARK + NO_FLUSH + AFTER_FLUSH,
                Self::OtlpMetrics => BATCH_DELAY + OTLP_METRICS_QUIET,
                Self::Logs | Self::Spans => BATCH_DELAY + SPANS_AND_LOGS_QUIET,
                Self::Traces => TRACE_STATS_WAIT + AFTER_TRACE_STATS,
            }
    }

    /// The groups of routes on which the intake must hold a request of the sender when the wait ends, one request in
    /// each group.
    fn required(self) -> &'static [&'static [RequestRoute]] {
        match self {
            Self::Dogstatsd => &[&DOGSTATSD_ROUTES],
            Self::OtlpMetrics => &[&[RequestRoute::Metrics]],
            Self::Logs => &[&[RequestRoute::Logs]],
            Self::Spans => &[&[RequestRoute::Spans]],
            Self::Traces => &[&[RequestRoute::Spans], &[RequestRoute::TraceStats]],
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    on: String,
    telemetry: Telemetry,
    sender: Sender,
    timeout: Timeout,
}

/// The routes, as a message names them, such as `metrics, events or service checks`.
fn described(routes: &[RequestRoute]) -> String {
    let names: Vec<&str> = routes
        .iter()
        .map(|route| match route {
            RequestRoute::Metrics => "metrics",
            RequestRoute::Spans => "spans",
            RequestRoute::TraceStats => "trace stats",
            RequestRoute::Logs => "logs",
            RequestRoute::Events => "events",
            RequestRoute::ServiceChecks => "service checks",
        })
        .collect();
    match names.split_last() {
        Some((last, [])) => last.to_string(),
        Some((last, rest)) => format!("{} or {}", rest.join(", "), last),
        None => String::new(),
    }
}

/// A duration as a message gives it, such as `7.8s`.
fn seconds(duration: Duration) -> String {
    format!("{:.1}s", duration.as_secs_f64())
}

/// The requests that the intake holds of the sender on some routes, as one read of [`LATEST`] shows them.
#[derive(Debug, Default)]
struct Held {
    requests: u64,
    /// The row of the latest of them, or `None` if there are none.
    latest: Option<LatestRequest>,
}

impl Held {
    fn of(rows: &[LatestRequest], sender: Sender, routes: &[RequestRoute]) -> Self {
        let mut held = Self::default();
        let of_sender = |row: &&LatestRequest| {
            routes.contains(&row.route) && row.user_agent.as_deref().and_then(Sender::of) == Some(sender)
        };
        for row in rows.iter().filter(of_sender) {
            held.requests += row.requests;
            if held.latest.as_ref().is_none_or(|latest| row.seq > latest.seq) {
                held.latest = Some(row.clone());
            }
        }
        held
    }

    /// The number of the latest request, or 0 if there is none. The intake numbers requests from 1.
    fn seq(&self) -> u64 {
        self.latest.as_ref().map_or(0, |latest| latest.seq)
    }

    /// How a message names the latest request, such as ` The last of 14 requests was request 431.`
    fn last(&self, with_time: bool) -> String {
        let Some(latest) = &self.latest else {
            return String::new();
        };
        let time = match (with_time, &latest.received_at) {
            (true, Some(at)) => format!(", received at {} by the intake's clock", at),
            _ => String::new(),
        };
        format!(
            " The last of {} requests was request {}{}.",
            self.requests, latest.seq, time
        )
    }
}

/// A wait that ends once the sender has sent nothing on some routes for a window.
#[derive(Debug)]
struct Quiet {
    routes: &'static [RequestRoute],
    window: Duration,
    /// When the wait started.
    since: Instant,
    /// How long after `since` the window starts at the earliest, however long ago the last request came.
    not_before: Duration,
    /// What the last read that worked showed, or `None` before the first one.
    held: Option<Held>,
    /// When the window last started: when the step saw a new request, or when the wait started.
    changed_at: Instant,
    /// Whether the last read that worked ended the wait.
    ended: bool,
}

impl Quiet {
    fn new(routes: &'static [RequestRoute], window: Duration, since: Instant) -> Self {
        Self {
            routes,
            window,
            since,
            not_before: Duration::ZERO,
            held: None,
            changed_at: since,
            ended: false,
        }
    }

    /// Takes in the rows of a read that started at `started`. A request of the sender that the first read that worked
    /// shows, or a new one that a later read shows, starts the window again when the read ends, because it can have
    /// arrived at any time before then.
    fn update(&mut self, rows: &[LatestRequest], sender: Sender, started: Instant) {
        let held = Held::of(rows, sender, self.routes);
        match &self.held {
            // An earlier read can have failed, so the window starts at the read that worked.
            None if held.seq() == 0 => self.changed_at = self.changed_at.max(started),
            None => self.changed_at = Instant::now(),
            Some(before) if before.seq() != held.seq() => self.changed_at = Instant::now(),
            Some(_) => {}
        }
        self.held = Some(held);
        self.ended = started >= self.changed_at.max(self.since + self.not_before) + self.window;
    }

    /// The sentence of a message that says the wait ended.
    fn passed(&self, sender: Sender, on: &str) -> String {
        let after = if self.not_before.is_zero() {
            String::new()
        } else {
            format!(" after the first {}s", self.not_before.as_secs())
        };
        format!(
            "No {} request from '{}' came to '{}' for {}s{}.{}",
            described(self.routes),
            sender.name(),
            on,
            self.window.as_secs(),
            after,
            self.held.as_ref().map_or(String::new(), |held| held.last(false))
        )
    }

    /// What a message says of a wait that the timeout ended.
    fn changing(&self, sender: Sender) -> String {
        format!(
            "{} requests from '{}' kept coming, and the step waits for {}s with none.{}",
            described(self.routes),
            sender.name(),
            self.window.as_secs(),
            self.held.as_ref().map_or(String::new(), |held| held.last(true))
        )
    }
}

/// Why the step stopped before its wait ended.
enum Stop {
    /// The timeout ended, and the message says which part of the wait was still going on.
    Changing(String),
    /// An answer did not decode, or the last read failed.
    Read(HandleError),
}

impl From<HandleError> for Stop {
    fn from(error: HandleError) -> Self {
        Self::Read(error)
    }
}

/// A wait that ended.
struct Settled {
    /// The sentences of the pass message that say what the step saw.
    message: String,
    /// The rows of the last read of [`LATEST`].
    rows: Vec<LatestRequest>,
}

/// The reads of one intake, until the timeout ends.
struct Intake<'a, F> {
    on: &'a str,
    /// Reads a route of the intake, within a limit.
    read: F,
    /// When the timeout ends.
    give_up: Instant,
    /// When the budget of the step ends, which limits every read.
    deadline: Instant,
}

impl<F, Fut> Intake<'_, F>
where
    F: FnMut(String, Duration) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, HandleError>>,
{
    /// Reads `route` every [`POLL_INTERVAL`] until `done` returns `true` for the answer of a read and the time at which
    /// that read started, or until the timeout ends. Returns the last answer, and whether `done` returned `true` for it.
    ///
    /// # Errors
    ///
    /// Returns a harness error if an answer does not decode, and the error of the last read if it failed.
    async fn poll<T: DeserializeOwned>(
        &mut self, route: &str, mut done: impl FnMut(&T, Instant) -> bool,
    ) -> Result<(T, bool), HandleError> {
        loop {
            let started = Instant::now();
            let limit = PROBE_TIMEOUT.min(self.deadline.saturating_duration_since(started));
            let read = (self.read)(route.to_string(), limit).await;
            let now = Instant::now();
            match read {
                Ok(body) => {
                    let answer: T = serde_json::from_slice(&body).map_err(|e| {
                        HandleError::Harness(format!(
                            "the answer of '{}' at {} does not decode: {}",
                            self.on, route, e
                        ))
                    })?;
                    let ended = done(&answer, started);
                    if ended || now >= self.give_up {
                        return Ok((answer, ended));
                    }
                }
                Err(error) if now >= self.give_up => {
                    let context =
                        |why: String| format!("the last read of {} from '{}' failed: {}", route, self.on, why);
                    return Err(match error {
                        HandleError::Harness(why) => HandleError::Harness(context(why)),
                        HandleError::Software(why) => HandleError::Software(context(why)),
                    });
                }
                Err(_) => {}
            }
            sleep_until((now + POLL_INTERVAL).min(self.give_up)).await;
        }
    }

    /// Reads [`LATEST`] until every wait of `waits` has ended, and returns the rows of the last read.
    ///
    /// # Errors
    ///
    /// Returns [`Stop::Changing`] if the timeout ends first, and [`Stop::Read`] as [`Self::poll`] does.
    async fn quiet(&mut self, waits: &mut [Quiet], sender: Sender) -> Result<Vec<LatestRequest>, Stop> {
        let (rows, ended) = self
            .poll(LATEST, |rows: &Vec<LatestRequest>, started| {
                for wait in waits.iter_mut() {
                    wait.update(rows, sender, started);
                }
                waits.iter().all(|wait| wait.ended)
            })
            .await?;
        if ended {
            return Ok(rows);
        }
        let changing = waits.iter().find(|wait| !wait.ended);
        Err(Stop::Changing(
            changing.map_or_else(String::new, |wait| wait.changing(sender)),
        ))
    }
}

/// Passes once the intake holds everything that the sender will send it, by the rule of the telemetry.
#[derive(Debug)]
struct IntakeSettled {
    on: String,
    telemetry: Telemetry,
    sender: Sender,
    timeout: Timeout,
}

impl IntakeSettled {
    /// Checks that the timeout covers the wait of the telemetry.
    ///
    /// # Errors
    ///
    /// Returns an error if `timeout` is shorter than the wait of `telemetry` when nothing is slow.
    fn new(fields: Fields) -> Result<Self, String> {
        let Fields {
            on,
            telemetry,
            sender,
            timeout,
        } = fields;
        let least = telemetry.least_timeout();
        if timeout.duration < least {
            return Err(format!(
                "timeout {} is shorter than the {} that the step needs for this telemetry when nothing is slow",
                timeout.text,
                seconds(least)
            ));
        }
        Ok(Self {
            on,
            telemetry,
            sender,
            timeout,
        })
    }

    /// Waits by the rule of the telemetry, from `start`.
    async fn settle<F, Fut>(&self, intake: &mut Intake<'_, F>, start: Instant) -> Result<Settled, Stop>
    where
        F: FnMut(String, Duration) -> Fut,
        Fut: Future<Output = Result<Vec<u8>, HandleError>>,
    {
        let quiet = |routes, window| Quiet::new(routes, window, start);
        let mut waits = match self.telemetry {
            Telemetry::Dogstatsd => return self.dogstatsd(intake, start).await,
            Telemetry::OtlpMetrics => vec![quiet(&[RequestRoute::Metrics], OTLP_METRICS_QUIET)],
            Telemetry::Logs => vec![quiet(&[RequestRoute::Logs], SPANS_AND_LOGS_QUIET)],
            Telemetry::Spans => vec![quiet(&[RequestRoute::Spans], SPANS_AND_LOGS_QUIET)],
            Telemetry::Traces => vec![
                quiet(&[RequestRoute::Spans], SPANS_AND_LOGS_QUIET),
                Quiet {
                    not_before: TRACE_STATS_WAIT,
                    ..quiet(&[RequestRoute::TraceStats], AFTER_TRACE_STATS)
                },
            ],
        };
        let rows = intake.quiet(&mut waits, self.sender).await?;
        let sentences: Vec<String> = waits.iter().map(|wait| wait.passed(self.sender, &self.on)).collect();
        Ok(Settled {
            message: sentences.join(" "),
            rows,
        })
    }

    /// Waits for the flush that follows the last DogStatsD bucket.
    async fn dogstatsd<F, Fut>(&self, intake: &mut Intake<'_, F>, start: Instant) -> Result<Settled, Stop>
    where
        F: FnMut(String, Duration) -> Fut,
        Fut: Future<Output = Result<Vec<u8>, HandleError>>,
    {
        let (on, sender) = (&self.on, self.sender.name());
        sleep_until(start + MARK).await;
        let (rows, _) = intake.poll(LATEST, |_: &Vec<LatestRequest>, _| true).await?;
        let cursor = rows
            .iter()
            .filter(|row| row.route == RequestRoute::Metrics)
            .map(|row| row.seq)
            .max()
            .unwrap_or(0);

        let is_flush = |record: &IntakeRequest<Vec<Metric>>| {
            record.header("user-agent").and_then(Sender::of) == Some(self.sender)
                && record
                    .items()
                    .iter()
                    .any(|metric| !is_internal_telemetry_name(metric.context().name()))
        };
        let no_flush = start + MARK + NO_FLUSH;
        let route = format!("{}?after={}", METRICS_REQUESTS, cursor);
        let (records, ended) = intake
            .poll(&route, |records: &Vec<IntakeRequest<Vec<Metric>>>, started| {
                started >= no_flush || records.iter().any(is_flush)
            })
            .await?;
        if !ended {
            return Err(Stop::Changing(format!(
                "the step had not looked for a flush of '{}' for {}s yet.",
                sender,
                NO_FLUSH.as_secs()
            )));
        }

        let Some(flush) = records.into_iter().find(is_flush) else {
            // Events and service checks carry no metric, so they can still be coming without a flush.
            let rows = intake
                .quiet(
                    &mut [Quiet::new(&DOGSTATSD_ROUTES, AFTER_FLUSH, Instant::now())],
                    self.sender,
                )
                .await?;
            return Ok(Settled {
                message: format!(
                    "'{}' got no flush from '{}' in the {}s after the step looked for one, so its last flush had \
                     already come, or is later than the step allows. Nothing came for {}s after.",
                    on,
                    sender,
                    NO_FLUSH.as_secs(),
                    AFTER_FLUSH.as_secs()
                ),
                rows,
            });
        };
        let seen = Instant::now();
        let rows = intake
            .quiet(&mut [Quiet::new(&DOGSTATSD_ROUTES, AFTER_FLUSH, seen)], self.sender)
            .await?;
        Ok(Settled {
            message: format!(
                "'{}' holds the flush of '{}' after its last bucket closed: request {} came {} after the bucket \
                 closed, and nothing came for {}s after it.",
                on,
                sender,
                flush.seq(),
                seconds(seen - (start + BUCKET_WIDTH)),
                AFTER_FLUSH.as_secs()
            ),
            rows,
        })
    }

    /// Waits, with `read` reading the intake, and reports what the step saw.
    async fn run_with<F, Fut>(&self, cx: &StepContext<'_>, read: F) -> StepReport
    where
        F: FnMut(String, Duration) -> Fut,
        Fut: Future<Output = Result<Vec<u8>, HandleError>>,
    {
        let start = Instant::now();
        let mut intake = Intake {
            on: &self.on,
            read,
            give_up: start + self.timeout.duration,
            deadline: cx.deadline,
        };
        let (status, message) = match self.settle(&mut intake, start).await {
            Ok(settled) => match self.missing(&settled.rows) {
                Some(message) => (StepStatus::Failed, message),
                None => (
                    StepStatus::Passed,
                    format!("{} Waited {}.", settled.message, seconds(start.elapsed())),
                ),
            },
            Err(Stop::Changing(why)) => (
                StepStatus::Failed,
                format!("'{}' was still changing after {}: {}", self.on, self.timeout.text, why),
            ),
            Err(Stop::Read(e)) => return stopped(e),
        };
        StepReport { status, message }
    }

    /// The message of a wait that ended with no request of the sender on the routes of the telemetry, or `None` if the
    /// intake holds one on each.
    fn missing(&self, rows: &[LatestRequest]) -> Option<String> {
        let routes = self
            .telemetry
            .required()
            .iter()
            .find(|routes| Held::of(rows, self.sender, routes).requests == 0)?;
        let mut others: BTreeMap<String, u64> = BTreeMap::new();
        for row in rows.iter().filter(|row| routes.contains(&row.route)) {
            let name = match row.user_agent.as_deref() {
                Some(user_agent) => Sender::of(user_agent)
                    .map_or_else(|| format!("'{}'", user_agent), |sender| sender.name().to_string()),
                None => "no User-Agent".to_string(),
            };
            *others.entry(name).or_default() += row.requests;
        }
        let others: Vec<String> = others
            .iter()
            .map(|(sender, requests)| format!("{} ({})", sender, requests))
            .collect();
        let names = described(routes);
        Some(format!(
            "'{}' holds no {} request from '{}'. It holds {} requests from: {}. Check `sender`.",
            self.on,
            names,
            self.sender.name(),
            names,
            if others.is_empty() {
                "none".to_string()
            } else {
                others.join(", ")
            }
        ))
    }
}

#[async_trait]
impl Step for IntakeSettled {
    fn name(&self) -> &'static str {
        "intake_settled"
    }

    fn needs(&self) -> Vec<Need> {
        vec![Need::Endpoint(
            self.on.clone(),
            API.to_string(),
            EndpointOperation::Request,
        )]
    }

    /// The timeout, and the last read of each part of the wait, which can end up to [`PROBE_TIMEOUT`] after the
    /// timeout. The parts follow each other: `dogstatsd` notes the metrics route, looks for the flush, and then waits
    /// for its routes to be quiet. The other rules have one part.
    fn budget(&self) -> Duration {
        let parts = if self.telemetry == Telemetry::Dogstatsd { 3 } else { 1 };
        self.timeout.duration + PROBE_TIMEOUT * parts
    }

    async fn run(&self, cx: &StepContext<'_>) -> StepReport {
        match cx.handle(&self.on) {
            Ok(handle) => {
                self.run_with(cx, |route, limit| async move { read(handle, &route, limit).await })
                    .await
            }
            Err(e) => stopped(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::core::observe::Kept;
    use crate::core::reference::Values;
    use crate::steps::intake::fixtures::{count, metric_json};

    const ADP: &str = "agent-data-plane/1.9.0";
    const AGENT: &str = "datadog-agent/7.87.0";

    /// A request that the scripted intake stores `at` after the step starts, with one metric of `name` on the metrics
    /// route.
    struct Sent {
        at: Duration,
        route: RequestRoute,
        user_agent: &'static str,
        name: &'static str,
    }

    fn sent(at_ms: u64, route: RequestRoute, user_agent: &'static str, name: &'static str) -> Sent {
        Sent {
            at: Duration::from_millis(at_ms),
            route,
            user_agent,
            name,
        }
    }

    /// The requests of an intake, in the order it stores them. The number of each is its place, from 1.
    struct Script(Vec<Sent>);

    impl Script {
        /// The requests stored within `elapsed`, with their numbers.
        fn stored(&self, elapsed: Duration) -> impl Iterator<Item = (u64, &Sent)> {
            (1..).zip(&self.0).take_while(move |(_, sent)| sent.at <= elapsed)
        }

        /// The answer of [`LATEST`] after `elapsed`.
        fn latest(&self, elapsed: Duration) -> Vec<u8> {
            let mut rows: BTreeMap<(RequestRoute, &str), LatestRequest> = BTreeMap::new();
            for (seq, sent) in self.stored(elapsed) {
                let row = rows.entry((sent.route, sent.user_agent)).or_insert(LatestRequest {
                    route: sent.route,
                    user_agent: Some(sent.user_agent.to_string()),
                    requests: 0,
                    seq: 0,
                    received_at: None,
                });
                row.requests += 1;
                row.seq = seq;
                row.received_at = Some(format!("+{}ms", sent.at.as_millis()));
            }
            serde_json::to_vec(&rows.into_values().collect::<Vec<_>>()).unwrap()
        }

        /// The answer of the metrics requests after `after`, after `elapsed`.
        fn after(&self, after: u64, elapsed: Duration) -> Vec<u8> {
            let records: Vec<_> = self
                .stored(elapsed)
                .filter(|(seq, sent)| *seq > after && sent.route == RequestRoute::Metrics)
                .map(|(seq, sent)| {
                    json!({
                        "seq": seq, "path": "/api/v2/series", "headers": {"user-agent": sent.user_agent},
                        "items": [metric_json(sent.name, &[], &[count(1.0)])],
                    })
                })
                .collect();
            serde_json::to_vec(&records).unwrap()
        }
    }

    fn step(fields: &str) -> IntakeSettled {
        let fields = StepFields::of(serde_saphyr::from_str(fields).unwrap());
        IntakeSettled::new(fields.decode().unwrap()).unwrap()
    }

    /// Runs `step` against an intake that stores the requests of `script`, and returns its report and how long it took.
    async fn settle(step: &IntakeSettled, script: &Script) -> (StepReport, Duration) {
        let suite = tempfile::tempdir().unwrap();
        let kept = Kept::new(&suite.path().join("logs"));
        let handles = BTreeMap::new();
        let values = Values::of_plan(&BTreeMap::new());
        let started = Instant::now();
        let cx = StepContext::new(&handles, &values, &kept, started + step.budget());
        let after = format!("{}?after=", METRICS_REQUESTS);
        let report = step
            .run_with(&cx, |route: String, _| {
                let answer = match route.strip_prefix(&after) {
                    Some(seq) => script.after(seq.parse().unwrap(), started.elapsed()),
                    None => script.latest(started.elapsed()),
                };
                async move { Ok(answer) }
            })
            .await;
        (report, started.elapsed())
    }

    #[track_caller]
    fn assert_report(report: &StepReport, status: StepStatus, parts: &[&str]) {
        assert_eq!(report.status, status, "{}", report.message);
        for part in parts {
            assert!(
                report.message.contains(part),
                "'{}' is not in: {}",
                part,
                report.message
            );
        }
    }

    #[test]
    fn the_least_timeout_keeps_slack_for_the_reads() {
        let least = |telemetry| format!("{:?}", Telemetry::least_timeout(telemetry));
        assert_eq!(least(Telemetry::Dogstatsd), "38.5s");
        assert_eq!(least(Telemetry::OtlpMetrics), "15.5s");
        assert_eq!(least(Telemetry::Logs), "15.5s");
        assert_eq!(least(Telemetry::Spans), "15.5s");
        assert_eq!(least(Telemetry::Traces), "40.5s");
    }

    #[tokio::test(start_paused = true)]
    async fn dogstatsd_waits_for_the_flush_after_the_last_bucket() {
        let liveness = "datadog.agent.data_plane.running";
        let script = Script(vec![
            sent(3_000, RequestRoute::Metrics, ADP, liveness),
            sent(11_500, RequestRoute::Metrics, ADP, "app.count"),
            sent(14_000, RequestRoute::Metrics, ADP, liveness),
            sent(19_000, RequestRoute::Metrics, ADP, "app.count"),
            sent(20_500, RequestRoute::Metrics, ADP, "app.count"),
        ]);
        let step = step("{on: intake, telemetry: dogstatsd, sender: adp, timeout: 2m}");
        let (report, elapsed) = settle(&step, &script).await;
        assert_report(
            &report,
            StepStatus::Passed,
            &[
                "holds the flush of 'adp'",
                "request 4 came 9.0s after the bucket closed",
            ],
        );
        // The request at 11.5s comes before the mark, so it can be the flush of a tick before the last bucket closed.
        // The liveness request at 14s is not the flush, and the request at 20.5s starts the 3s again.
        assert_eq!(elapsed, Duration::from_millis(23_500));
    }

    #[tokio::test(start_paused = true)]
    async fn dogstatsd_without_a_flush_ends_after_twenty_seconds() {
        let script = Script(vec![
            sent(1_000, RequestRoute::Metrics, AGENT, "app.count"),
            sent(34_000, RequestRoute::Events, AGENT, ""),
        ]);
        let step = step("{on: intake, telemetry: dogstatsd, sender: agent, timeout: 2m}");
        let (report, elapsed) = settle(&step, &script).await;
        assert_report(
            &report,
            StepStatus::Passed,
            &["got no flush from 'agent' in the 20s", "Nothing came for 3s after."],
        );
        // The search for a flush ends at 33s, and the events request at 34s starts the 3s again.
        assert_eq!(elapsed, Duration::from_secs(37));
    }

    #[tokio::test(start_paused = true)]
    async fn a_sender_that_keeps_sending_fails_at_the_timeout() {
        let script = Script(
            (0..60)
                .map(|n| sent(n * 2_000, RequestRoute::Metrics, ADP, "otlp.gauge"))
                .collect(),
        );
        let step = step("{on: intake, telemetry: otlp_metrics, sender: adp, timeout: 30s}");
        let (report, elapsed) = settle(&step, &script).await;
        assert_report(
            &report,
            StepStatus::Failed,
            &[
                "'intake' was still changing after 30s: metrics requests from 'adp' kept coming, and the step waits \
                 for 8s with none.",
                "The last of 16 requests was request 16, received at +30000ms",
            ],
        );
        assert_eq!(elapsed, Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn an_intake_with_nothing_from_the_sender_fails() {
        let script = Script(vec![
            sent(500, RequestRoute::Logs, AGENT, ""),
            sent(1_000, RequestRoute::Logs, AGENT, ""),
        ]);
        let step = step("{on: intake, telemetry: logs, sender: adp, timeout: 2m}");
        let (report, _) = settle(&step, &script).await;
        assert_report(
            &report,
            StepStatus::Failed,
            &["'intake' holds no logs request from 'adp'. It holds logs requests from: agent (2). Check `sender`."],
        );
    }

    #[tokio::test(start_paused = true)]
    async fn traces_waits_for_the_statistics() {
        let mut sends: Vec<Sent> = (0..5).map(|n| sent(n * 500, RequestRoute::Spans, ADP, "")).collect();
        sends.extend([
            sent(21_000, RequestRoute::TraceStats, ADP, ""),
            sent(31_000, RequestRoute::TraceStats, ADP, ""),
        ]);
        let step = step("{on: intake, telemetry: traces, sender: adp, timeout: 2m}");
        let (report, elapsed) = settle(&step, &Script(sends)).await;
        assert_report(
            &report,
            StepStatus::Passed,
            &[
                "No spans request from 'adp' came to 'intake' for 8s. The last of 5 requests was request 5.",
                "No trace stats request from 'adp' came to 'intake' for 3s after the first 35s. The last of 2 requests",
            ],
        );
        // The spans stop at 2s, so their wait ends at 10s. The statistics stop at 31s, and their 3s start at 35s.
        assert_eq!(elapsed, Duration::from_secs(38));
    }
}
