//! Reports how long DogStatsD was offline across an Agent Data Plane restart.
//!
//! At startup, the reporter reads the Unix time, in seconds, that the previous process last wrote to a heartbeat file.
//! When the DogStatsD listeners accept traffic, it sends the time since that value as a gauge, one time. From then on,
//! it writes the current time to the heartbeat file every heartbeat interval. Thus, the heartbeat records the last time
//! that DogStatsD accepted traffic.
//!
//! This mirrors the core Agent's offline reporter (`comp/offlinereporter`). The reporter uses its own heartbeat file
//! and metric name, because the core Agent and ADP can share `run_path`.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use saluki_common::time::{Clock, SystemClock};
use saluki_components::sources::DogStatsDListening;
use saluki_core::{
    accounting::{MemoryBounds, MemoryBoundsBuilder},
    components::{sources::*, BuildContext},
    data_model::event::{
        metric::{context::Context, Metric},
        Event, EventType,
    },
    topology::OutputDefinition,
};
use saluki_error::GenericError;
use stringtheory::MetaString;
use tokio::{
    fs, pin, select,
    time::{interval_at, Instant, MissedTickBehavior},
};
use tracing::{debug, warn};

/// Name of the heartbeat file under `run_path`.
///
/// The core Agent writes `agent_heartbeat` in the same directory, so this name must differ from it.
const HEARTBEAT_FILE_NAME: &str = "agent_data_plane_heartbeat";

/// Name of the gauge that holds the offline duration, in seconds.
///
/// The `datadog.agent.data_plane.` prefix is the prefix of the metrics that ADP sends, such as
/// `datadog.agent.data_plane.running`.
const OFFLINE_DURATION_METRIC_NAME: &str = "datadog.agent.data_plane.dogstatsd.offline_duration_seconds";

/// Minimum time between two logs of a failed heartbeat write.
const WRITE_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Offline reporter source.
///
/// Writes a heartbeat file, and sends the time since the previous process's last heartbeat after the DogStatsD
/// listeners accept traffic.
pub struct OfflineReporterConfiguration {
    hostname: MetaString,
    heartbeat_path: PathBuf,
    heartbeat_interval: Duration,
    listening: DogStatsDListening,
    clock: Arc<dyn Clock>,
}

impl OfflineReporterConfiguration {
    /// Creates a reporter that writes its heartbeat file in `run_path` every `heartbeat_interval`.
    ///
    /// The reporter sends the offline duration with `hostname` after `listening` is raised. Metrics carry their own
    /// hostname: the metrics pipeline doesn't add one.
    pub fn new(
        hostname: MetaString, run_path: &Path, heartbeat_interval: Duration, listening: DogStatsDListening,
    ) -> Self {
        Self {
            hostname,
            heartbeat_path: run_path.join(HEARTBEAT_FILE_NAME),
            heartbeat_interval,
            listening,
            clock: Arc::new(SystemClock),
        }
    }

    #[cfg(test)]
    fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }
}

#[async_trait]
impl SourceBuilder for OfflineReporterConfiguration {
    async fn build(&self, _context: BuildContext) -> Result<Box<dyn Source + Send>, GenericError> {
        Ok(Box::new(OfflineReporter {
            metric_context: Context::from_static_name(OFFLINE_DURATION_METRIC_NAME).with_host(self.hostname.clone()),
            heartbeat_path: self.heartbeat_path.clone(),
            heartbeat_interval: self.heartbeat_interval,
            listening: self.listening.clone(),
            clock: Arc::clone(&self.clock),
        }))
    }

    fn outputs(&self) -> &[OutputDefinition<EventType>] {
        static OUTPUTS: LazyLock<Vec<OutputDefinition<EventType>>> =
            LazyLock::new(|| vec![OutputDefinition::default_output(EventType::Metric)]);
        &OUTPUTS
    }
}

impl MemoryBounds for OfflineReporterConfiguration {
    fn specify_bounds(&self, builder: &mut MemoryBoundsBuilder) {
        builder
            .minimum()
            .with_single_value::<OfflineReporter>("offline reporter source");
    }
}

struct OfflineReporter {
    metric_context: Context,
    heartbeat_path: PathBuf,
    heartbeat_interval: Duration,
    listening: DogStatsDListening,
    clock: Arc<dyn Clock>,
}

impl OfflineReporter {
    /// Writes `now` to the heartbeat file, and logs a failure at most once per [`WRITE_FAILURE_LOG_INTERVAL`].
    async fn write_heartbeat(&self, now: SystemTime, last_failure_log: &mut Option<Instant>) {
        let Err(error) = write_heartbeat_file(&self.heartbeat_path, unix_seconds(now)).await else {
            return;
        };

        let now = Instant::now();
        if last_failure_log.is_none_or(|last| now.duration_since(last) >= WRITE_FAILURE_LOG_INTERVAL) {
            warn!(path = %self.heartbeat_path.display(), %error, "Failed to write the heartbeat file.");
            *last_failure_log = Some(now);
        }
    }

    /// Returns the offline duration metric: the time from `previous` until `now`.
    ///
    /// Returns `None` if `previous` is outside the range of the system clock, or later than `now`, because the clock
    /// then moved backwards across the restart.
    fn offline_duration_metric(&self, previous: u64, now: SystemTime) -> Option<Event> {
        let Some(previous_time) = UNIX_EPOCH.checked_add(Duration::from_secs(previous)) else {
            warn!(
                previous,
                "The previous heartbeat is outside the system clock range. The offline duration won't be reported."
            );
            return None;
        };
        let Ok(offline) = now.duration_since(previous_time) else {
            warn!(
                previous,
                "The previous heartbeat is later than now. The offline duration won't be reported."
            );
            return None;
        };
        let value = (unix_seconds(now), offline.as_secs_f64());
        Some(Event::Metric(Metric::gauge(self.metric_context.clone(), value)))
    }
}

#[async_trait]
impl Source for OfflineReporter {
    async fn run(self: Box<Self>, mut context: SourceContext) -> Result<(), GenericError> {
        let global_shutdown = context.take_shutdown_handle();
        pin!(global_shutdown);

        let mut health = context.take_health_handle();

        // The heartbeat records the last time DogStatsD accepted traffic, so nothing is written until DogStatsD accepts
        // traffic again. A process that stops before then, or that runs without listeners, leaves the previous value in
        // place, and the next report covers the whole time that DogStatsD couldn't accept traffic.
        let previous = read_heartbeat_file(&self.heartbeat_path).await.unwrap_or_else(|error| {
            warn!(path = %self.heartbeat_path.display(), %error, "Failed to read the previous heartbeat.");
            None
        });

        let listening = self.listening.wait();
        pin!(listening);

        health.mark_ready();
        debug!(path = %self.heartbeat_path.display(), "Offline reporter started.");

        loop {
            select! {
                _ = &mut global_shutdown => {
                    debug!("Offline reporter stopped before DogStatsD accepted traffic.");
                    return Ok(());
                },
                _ = health.live() => continue,
                _ = &mut listening => break,
            }
        }

        // The gap ends when DogStatsD accepts traffic. The same time goes to the heartbeat file, so the time that the
        // write takes doesn't count as offline time.
        let listening_at = self.clock.now();
        let mut last_failure_log = None;
        self.write_heartbeat(listening_at, &mut last_failure_log).await;
        if let Some(metric) = previous.and_then(|previous| self.offline_duration_metric(previous, listening_at)) {
            debug!("DogStatsD accepts traffic. Reporting the offline duration.");
            if let Err(error) = context.dispatcher().dispatch_one(metric).await {
                warn!(%error, "Failed to dispatch the offline duration metric.");
            }
        }

        // The first write is done, so the first tick comes one interval later.
        let mut heartbeat_ticks = interval_at(Instant::now() + self.heartbeat_interval, self.heartbeat_interval);
        heartbeat_ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            select! {
                _ = &mut global_shutdown => break,
                _ = health.live() => continue,
                _ = heartbeat_ticks.tick() => self.write_heartbeat(self.clock.now(), &mut last_failure_log).await,
            }
        }

        debug!("Offline reporter stopped.");
        Ok(())
    }
}

/// Reads the Unix time in the heartbeat file. Returns `Ok(None)` if the file doesn't exist.
async fn read_heartbeat_file(path: &Path) -> io::Result<Option<u64>> {
    let contents = match fs::read_to_string(path).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let value = contents.trim();
    value.parse().map(Some).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid heartbeat {value:?}: {error}"),
        )
    })
}

/// Replaces the Unix time in the heartbeat file.
///
/// The value goes to a temporary file next to the heartbeat file, and a rename then replaces the heartbeat file. Thus,
/// a reader never sees a partial write.
async fn write_heartbeat_file(path: &Path, unix_seconds: u64) -> io::Result<()> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, unix_seconds.to_string()).await?;
    fs::rename(&temporary, path).await
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::fs as std_fs;

    use saluki_common::time::ManualClock;
    use saluki_core::{
        components::test_util::{ComponentControl, NoInput, Outputs, TestComponentDriver},
        data_model::event::metric::MetricValues,
        topology::EventsBuffer,
    };
    use tempfile::TempDir;
    use tokio::time::{advance, sleep, timeout};

    use super::*;

    /// Returns the time `millis` milliseconds after the Unix epoch.
    fn unix_millis(millis: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(millis)
    }

    // These tests run with paused Tokio time. Time moves only through `advance`, or when every task waits on a timer.
    // A blocking file write holds time still until it finishes.

    const INTERVAL: Duration = Duration::from_secs(5);

    struct Fixture {
        run_path: TempDir,
        listening: DogStatsDListening,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                run_path: tempfile::tempdir().expect("temp directory should be created"),
                listening: DogStatsDListening::new(),
            }
        }

        fn heartbeat_path(&self) -> PathBuf {
            self.run_path.path().join(HEARTBEAT_FILE_NAME)
        }

        fn write_previous_heartbeat(&self, contents: &str) {
            std_fs::write(self.heartbeat_path(), contents).expect("previous heartbeat should be written");
        }

        async fn start(
            &self, run_path: &Path, clock: Arc<ManualClock>,
        ) -> (ComponentControl<NoInput>, Outputs<EventsBuffer>) {
            let config = OfflineReporterConfiguration::new("host-a".into(), run_path, INTERVAL, self.listening.clone())
                .with_clock(clock);
            let (control, outputs) = TestComponentDriver::source(config)
                .await
                .expect("the offline reporter should build");
            control.wait_until_ready().await;
            (control, outputs)
        }
    }

    fn read(path: &Path) -> Option<String> {
        std_fs::read_to_string(path).ok()
    }

    /// Waits until the file at `path` holds `expected`.
    async fn wait_for_heartbeat(path: &Path, expected: &str) {
        timeout(Duration::from_secs(60), async {
            while read(path).as_deref() != Some(expected) {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the heartbeat should become {expected:?}, got {:?}", read(path)));
    }

    async fn shutdown_and_collect(
        control: ComponentControl<NoInput>, mut outputs: Outputs<EventsBuffer>,
    ) -> Vec<Event> {
        control
            .shutdown()
            .await
            .expect("the offline reporter should stop cleanly");
        outputs.default_output().collect_events().await
    }

    #[tokio::test(start_paused = true)]
    async fn reports_the_gap_since_the_previous_heartbeat_once_dogstatsd_accepts_traffic() {
        let fixture = Fixture::new();
        fixture.write_previous_heartbeat("1700000000");

        let clock = Arc::new(ManualClock::new(unix_millis(1_700_000_030_000)));
        let (control, mut outputs) = fixture.start(fixture.run_path.path(), Arc::clone(&clock)).await;

        // Before DogStatsD accepts traffic, many intervals pass without a report or a heartbeat write.
        advance(INTERVAL * 10).await;
        assert!(outputs.default_output().try_next().is_none());
        assert_eq!(read(&fixture.heartbeat_path()).as_deref(), Some("1700000000"));

        // The offline duration ends when DogStatsD accepts traffic, not when the reporter started.
        clock.set(unix_millis(1_700_000_042_500));
        fixture.listening.mark_listening_for_test();

        let events = outputs
            .default_output()
            .next()
            .await
            .expect("the output should stay open");
        let metric = events
            .into_iter()
            .next()
            .and_then(|event| event.try_into_metric())
            .expect("the output should carry the metric");
        assert_eq!(metric.context().name(), OFFLINE_DURATION_METRIC_NAME);
        assert_eq!(metric.context().host(), Some("host-a"));
        assert!(metric.context().tags().is_empty());
        assert_eq!(metric.values(), &MetricValues::gauge((1_700_000_042, 42.5)));
        assert_eq!(read(&fixture.heartbeat_path()).as_deref(), Some("1700000042"));

        // The report happens one time.
        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_before_dogstatsd_accepts_traffic_keeps_the_previous_heartbeat() {
        // A process that crash-loops before its listeners start must not shorten the next report.
        let fixture = Fixture::new();
        fixture.write_previous_heartbeat("1700000000");

        let clock = Arc::new(ManualClock::new(unix_millis(1_700_000_030_000)));
        let (control, outputs) = fixture.start(fixture.run_path.path(), clock).await;
        advance(INTERVAL * 10).await;

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
        assert_eq!(read(&fixture.heartbeat_path()).as_deref(), Some("1700000000"));
    }

    #[tokio::test(start_paused = true)]
    async fn reports_nothing_without_a_usable_previous_heartbeat() {
        // A first run, an unreadable value, a value later than now, and a value outside the range of the system clock.
        for previous in [
            None,
            Some("not a timestamp"),
            Some("1700000100"),
            Some("18446744073709551615"),
        ] {
            let fixture = Fixture::new();
            if let Some(previous) = previous {
                fixture.write_previous_heartbeat(previous);
            }
            fixture.listening.mark_listening_for_test();

            let clock = Arc::new(ManualClock::new(unix_millis(1_700_000_000_000)));
            let (control, outputs) = fixture.start(fixture.run_path.path(), clock).await;

            wait_for_heartbeat(&fixture.heartbeat_path(), "1700000000").await;
            assert!(shutdown_and_collect(control, outputs).await.is_empty(), "{previous:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reports_and_writes_the_time_dogstatsd_starts_accepting_traffic() {
        /// Clock that moves forward one second at each read.
        struct SteppingClock(std::sync::atomic::AtomicU64);

        impl Clock for SteppingClock {
            fn now(&self) -> SystemTime {
                let seconds = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                UNIX_EPOCH + Duration::from_secs(seconds)
            }
        }

        let fixture = Fixture::new();
        fixture.write_previous_heartbeat("1700000000");
        fixture.listening.mark_listening_for_test();

        let clock = Arc::new(SteppingClock(1_700_000_010.into()));
        let config = OfflineReporterConfiguration::new(
            "host-a".into(),
            fixture.run_path.path(),
            INTERVAL,
            fixture.listening.clone(),
        )
        .with_clock(clock);
        let (control, mut outputs) = TestComponentDriver::source(config)
            .await
            .expect("the offline reporter should build");

        // One clock read gives both the end of the gap and the new heartbeat.
        let events = outputs
            .default_output()
            .next()
            .await
            .expect("the output should stay open");
        let metric = events
            .into_iter()
            .next()
            .and_then(|event| event.try_into_metric())
            .expect("the output should carry the metric");
        assert_eq!(metric.values(), &MetricValues::gauge((1_700_000_010, 10.0)));
        assert_eq!(read(&fixture.heartbeat_path()).as_deref(), Some("1700000010"));

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn writes_a_heartbeat_every_interval() {
        let fixture = Fixture::new();
        fixture.listening.mark_listening_for_test();

        let clock = Arc::new(ManualClock::new(unix_millis(1_700_000_000_000)));
        let (control, outputs) = fixture.start(fixture.run_path.path(), Arc::clone(&clock)).await;
        wait_for_heartbeat(&fixture.heartbeat_path(), "1700000000").await;

        for second in [5, 10] {
            clock.set(unix_millis(1_700_000_000_000 + second * 1000));
            advance(INTERVAL).await;
            wait_for_heartbeat(&fixture.heartbeat_path(), &format!("{}", 1_700_000_000 + second)).await;
        }

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn retries_the_heartbeat_at_each_interval_until_run_path_exists() {
        let fixture = Fixture::new();
        fixture.listening.mark_listening_for_test();
        let missing = fixture.run_path.path().join("missing");

        let clock = Arc::new(ManualClock::new(unix_millis(1_700_000_000_000)));
        let (control, outputs) = fixture.start(&missing, Arc::clone(&clock)).await;

        // Failed writes don't stop the reporter, and don't create the directory.
        advance(INTERVAL * 10).await;
        assert!(!control.is_finished());
        assert!(!missing.exists());

        // The next interval write succeeds once the directory exists.
        std_fs::create_dir(&missing).expect("run path should be created");
        clock.set(unix_millis(1_700_000_060_000));
        advance(INTERVAL).await;
        wait_for_heartbeat(&missing.join(HEARTBEAT_FILE_NAME), "1700000060").await;

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test]
    async fn heartbeat_file_round_trips() {
        let run_path = tempfile::tempdir().expect("temp directory should be created");
        let path = run_path.path().join(HEARTBEAT_FILE_NAME);

        let read = || read_heartbeat_file(&path);
        assert_eq!(read().await.expect("a missing file is a first run"), None);
        write_heartbeat_file(&path, 1_700_000_000)
            .await
            .expect("the heartbeat should be written");
        write_heartbeat_file(&path, 1_700_000_005)
            .await
            .expect("the heartbeat should be replaced");
        assert_eq!(read().await.expect("the heartbeat should be read"), Some(1_700_000_005));

        // Only the heartbeat file remains: the rename moves the temporary file into place.
        let entries: Vec<_> = std_fs::read_dir(run_path.path())
            .expect("run path should be readable")
            .map(|entry| entry.expect("entry should be readable").file_name())
            .collect();
        assert_eq!(entries, [HEARTBEAT_FILE_NAME]);
    }
}
