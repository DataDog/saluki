//! Reports how long DogStatsD was offline across an Agent Data Plane restart.
//!
//! While the reporter runs, it writes the current Unix time, in seconds, to a heartbeat file every heartbeat interval.
//! At startup, it first reads the value that the previous process wrote, and then writes a new one. When the DogStatsD
//! listeners accept traffic, it sends the time since the previous value as a gauge, one time.
//!
//! This mirrors the core Agent's offline reporter (`comp/offlinereporter`). The reporter uses its own heartbeat file
//! and metric name, because the core Agent and ADP can share `run_path`.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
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
    pin, select,
    task::spawn_blocking,
    time::{interval_at, Instant, MissedTickBehavior},
};
use tracing::{debug, info, warn};

/// Name of the heartbeat file under `run_path`.
///
/// The core Agent writes `agent_heartbeat` in the same directory, so this name must differ from it.
const HEARTBEAT_FILE_NAME: &str = "agent_data_plane_heartbeat";

/// Name of the gauge that holds the offline duration, in seconds.
const OFFLINE_DURATION_METRIC_NAME: &str = "datadog.agent_data_plane.dogstatsd.offline_duration_seconds";

/// Minimum time between two logs of a failed heartbeat write.
const WRITE_FAILURE_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Source of the current time.
///
/// Tests replace it to control the values that the reporter writes and reports.
pub(crate) trait Clock: Send + Sync {
    /// Returns the current time.
    fn now(&self) -> SystemTime;
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Offline reporter source.
///
/// Writes a heartbeat file, and sends the time since the previous process's last heartbeat after the DogStatsD
/// listeners accept traffic.
pub struct OfflineReporterConfiguration {
    hostname: MetaString,
    heartbeat_file: HeartbeatFile,
    heartbeat_interval: Duration,
    listening: DogStatsDListening,
    clock: Arc<dyn Clock>,
}

impl OfflineReporterConfiguration {
    /// Creates a reporter that writes its heartbeat file in `run_path` every `heartbeat_interval`.
    ///
    /// The reporter sends the offline duration with `hostname` after `listening` is raised.
    pub fn new(
        hostname: MetaString, run_path: &Path, heartbeat_interval: Duration, listening: DogStatsDListening,
    ) -> Self {
        Self {
            hostname,
            heartbeat_file: HeartbeatFile::new(run_path.join(HEARTBEAT_FILE_NAME)),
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
            heartbeat_file: self.heartbeat_file.clone(),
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
    heartbeat_file: HeartbeatFile,
    heartbeat_interval: Duration,
    listening: DogStatsDListening,
    clock: Arc<dyn Clock>,
}

impl OfflineReporter {
    /// Reads the value of the previous process's last heartbeat.
    ///
    /// Returns `None` on the first run, and when the file can't be read.
    async fn read_previous_heartbeat(&self) -> Option<u64> {
        let heartbeat_file = self.heartbeat_file.clone();
        match spawn_blocking(move || heartbeat_file.read()).await {
            Ok(Ok(previous)) => previous,
            Ok(Err(error)) => {
                warn!(
                    path = %self.heartbeat_file.path.display(),
                    error = %error,
                    "Failed to read the previous heartbeat. The offline duration won't be reported."
                );
                None
            }
            Err(error) => {
                warn!(error = %error, "Failed to read the previous heartbeat. The offline duration won't be reported.");
                None
            }
        }
    }

    /// Writes the current time to the heartbeat file.
    async fn write_heartbeat(&self) -> io::Result<()> {
        let heartbeat_file = self.heartbeat_file.clone();
        let now = unix_seconds(self.clock.now());
        spawn_blocking(move || heartbeat_file.write(now))
            .await
            .unwrap_or_else(|error| Err(io::Error::other(error)))
    }

    /// Builds the offline duration metric: the time from `previous` until now.
    ///
    /// Returns `None` if `previous` is later than now, since the clock then moved backwards across the restart.
    fn offline_duration_metric(&self, previous: u64) -> Option<Event> {
        let now = self.clock.now();
        let previous_time = UNIX_EPOCH + Duration::from_secs(previous);
        match now.duration_since(previous_time) {
            Ok(offline) => Some(Event::Metric(Metric::gauge(
                self.metric_context.clone(),
                (unix_seconds(now), offline.as_secs_f64()),
            ))),
            Err(_) => {
                warn!(
                    previous,
                    now = unix_seconds(now),
                    "The previous heartbeat is later than the current time. The offline duration won't be reported."
                );
                None
            }
        }
    }
}

#[async_trait]
impl Source for OfflineReporter {
    async fn run(self: Box<Self>, mut context: SourceContext) -> Result<(), GenericError> {
        let global_shutdown = context.take_shutdown_handle();
        pin!(global_shutdown);

        let mut health = context.take_health_handle();

        // Read the previous value before the first write replaces it.
        let mut pending_report = self.read_previous_heartbeat().await;
        let mut write_failures = WriteFailureLog::default();
        if let Err(error) = self.write_heartbeat().await {
            write_failures.record(&self.heartbeat_file.path, &error);
        }

        // The first write is done, so the first tick comes one interval later.
        let mut heartbeat_ticks = interval_at(Instant::now() + self.heartbeat_interval, self.heartbeat_interval);
        heartbeat_ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let listening = self.listening.wait();
        pin!(listening);

        health.mark_ready();
        debug!(path = %self.heartbeat_file.path.display(), "Offline reporter started.");

        loop {
            select! {
                _ = &mut global_shutdown => {
                    debug!("Received shutdown signal.");
                    break;
                },
                _ = health.live() => continue,
                _ = heartbeat_ticks.tick() => {
                    if let Err(error) = self.write_heartbeat().await {
                        write_failures.record(&self.heartbeat_file.path, &error);
                    }
                },
                _ = &mut listening, if pending_report.is_some() => {
                    let Some(previous) = pending_report.take() else { continue };
                    let Some(metric) = self.offline_duration_metric(previous) else { continue };

                    info!(previous, "DogStatsD accepts traffic. Reporting the offline duration.");
                    if let Err(error) = context.dispatcher().dispatch_one(metric).await {
                        warn!(error = %error, "Failed to dispatch the offline duration metric.");
                    }
                },
            }
        }

        debug!("Offline reporter stopped.");
        Ok(())
    }
}

/// Heartbeat file that holds a Unix time, in seconds.
#[derive(Clone)]
struct HeartbeatFile {
    path: PathBuf,
    temp_path: PathBuf,
}

impl HeartbeatFile {
    fn new(path: PathBuf) -> Self {
        let mut temp_name = path.file_name().unwrap_or_default().to_os_string();
        temp_name.push(".tmp");
        let temp_path = path.with_file_name(temp_name);
        Self { path, temp_path }
    }

    /// Reads the time in the file.
    ///
    /// Returns `Ok(None)` if the file doesn't exist.
    fn read(&self) -> io::Result<Option<u64>> {
        let contents = match fs::read_to_string(&self.path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        contents.trim().parse().map(Some).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid heartbeat value {:?}: {error}", contents.trim()),
            )
        })
    }

    /// Replaces the time in the file.
    ///
    /// The value goes to a temporary file first, and a rename then replaces the heartbeat file. Thus, a reader sees
    /// either the old value or the new value, and never a partial write.
    fn write(&self, unix_seconds: u64) -> io::Result<()> {
        let result = write_owner_only(&self.temp_path, unix_seconds.to_string().as_bytes())
            .and_then(|()| fs::rename(&self.temp_path, &self.path));
        if result.is_err() {
            let _ = fs::remove_file(&self.temp_path);
        }
        result
    }
}

/// Writes `contents` to a new or truncated file at `path` that only its owner can read or write, like the core Agent's
/// heartbeat file.
fn write_owner_only(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write as _;

    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents)
}

/// Rate limit for the logs of failed heartbeat writes.
#[derive(Default)]
struct WriteFailureLog {
    last_logged: Option<Instant>,
    suppressed: u64,
}

impl WriteFailureLog {
    fn record(&mut self, path: &Path, error: &io::Error) {
        let now = Instant::now();
        if self
            .last_logged
            .is_some_and(|last| now.duration_since(last) < WRITE_FAILURE_LOG_INTERVAL)
        {
            self.suppressed += 1;
            return;
        }

        warn!(
            path = %path.display(),
            error = %error,
            suppressed_failures = self.suppressed,
            "Failed to write the heartbeat file. Retrying at the next heartbeat."
        );
        self.last_logged = Some(now);
        self.suppressed = 0;
    }
}

fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use saluki_core::{
        components::test_util::{ComponentControl, NoInput, Outputs, TestComponentDriver},
        data_model::event::metric::MetricValues,
        topology::EventsBuffer,
    };
    use tempfile::TempDir;
    use tokio::time::{sleep, timeout};

    use super::*;

    const HOSTNAME: &str = "host-a";

    /// Bound on waits for a file change, so a hang fails rather than stalling the suite.
    const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

    /// Clock that returns a time the test sets, in milliseconds since the Unix epoch.
    #[derive(Default)]
    struct ManualClock {
        unix_millis: AtomicU64,
    }

    impl ManualClock {
        fn at_millis(unix_millis: u64) -> Arc<Self> {
            let clock = Self::default();
            clock.set_millis(unix_millis);
            Arc::new(clock)
        }

        fn set_millis(&self, unix_millis: u64) {
            self.unix_millis.store(unix_millis, Ordering::SeqCst);
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> SystemTime {
            UNIX_EPOCH + Duration::from_millis(self.unix_millis.load(Ordering::SeqCst))
        }
    }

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
            fs::write(self.heartbeat_path(), contents).expect("previous heartbeat should be written");
        }

        fn heartbeat(&self) -> Option<String> {
            fs::read_to_string(self.heartbeat_path()).ok()
        }

        fn configuration(
            &self, run_path: &Path, interval: Duration, clock: Arc<ManualClock>,
        ) -> OfflineReporterConfiguration {
            OfflineReporterConfiguration::new(HOSTNAME.into(), run_path, interval, self.listening.clone())
                .with_clock(clock)
        }

        async fn start(
            &self, interval: Duration, clock: Arc<ManualClock>,
        ) -> (ComponentControl<NoInput>, Outputs<EventsBuffer>) {
            self.start_in(self.run_path.path(), interval, clock).await
        }

        async fn start_in(
            &self, run_path: &Path, interval: Duration, clock: Arc<ManualClock>,
        ) -> (ComponentControl<NoInput>, Outputs<EventsBuffer>) {
            let (control, outputs) = TestComponentDriver::source(self.configuration(run_path, interval, clock))
                .await
                .expect("the offline reporter should build");
            control.wait_until_ready().await;
            (control, outputs)
        }

        async fn wait_for_heartbeat(&self, expected: &str) {
            timeout(WAIT_TIMEOUT, async {
                while self.heartbeat().as_deref() != Some(expected) {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the heartbeat should become {expected:?}, got {:?}", self.heartbeat()));
        }
    }

    /// Long enough that no interval write happens during a test that doesn't want one.
    const LONG_INTERVAL: Duration = Duration::from_secs(3600);

    async fn next_metric(outputs: &mut Outputs<EventsBuffer>) -> Metric {
        let events = outputs
            .default_output()
            .next()
            .await
            .expect("the output should stay open");
        let mut metrics = events.into_iter().filter_map(|event| event.try_into_metric());
        let metric = metrics.next().expect("the output should carry a metric");
        assert!(metrics.next().is_none(), "the output should carry one metric");
        metric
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

    #[tokio::test]
    async fn reports_the_time_since_the_previous_heartbeat_and_then_replaces_it() {
        let fixture = Fixture::new();
        fixture.write_previous_heartbeat("1700000000");
        fixture.listening.mark_listening_for_test();

        let clock = ManualClock::at_millis(1_700_000_090_500);
        let (control, mut outputs) = fixture.start(LONG_INTERVAL, clock).await;

        // Startup read the previous value before it wrote the new one.
        assert_eq!(fixture.heartbeat().as_deref(), Some("1700000090"));

        let metric = next_metric(&mut outputs).await;
        assert_eq!(metric.context().name(), OFFLINE_DURATION_METRIC_NAME);
        assert_eq!(metric.context().host(), Some(HOSTNAME));
        assert!(metric.context().tags().is_empty());
        assert_eq!(metric.values(), &MetricValues::gauge((1_700_000_090, 90.5)));

        // The report happens one time.
        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test]
    async fn reports_only_after_dogstatsd_accepts_traffic() {
        let fixture = Fixture::new();
        fixture.write_previous_heartbeat("1700000000");

        let clock = ManualClock::at_millis(1_700_000_030_000);
        let (control, mut outputs) = fixture.start(LONG_INTERVAL, Arc::clone(&clock)).await;

        // The heartbeat doesn't wait for DogStatsD, but the report does.
        assert_eq!(fixture.heartbeat().as_deref(), Some("1700000030"));
        sleep(Duration::from_millis(100)).await;
        assert!(outputs.default_output().try_next().is_none());

        // The offline duration ends when DogStatsD accepts traffic, not when the reporter started.
        clock.set_millis(1_700_000_042_000);
        fixture.listening.mark_listening_for_test();

        let metric = next_metric(&mut outputs).await;
        assert_eq!(metric.values(), &MetricValues::gauge((1_700_000_042, 42.0)));

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test]
    async fn first_run_writes_a_heartbeat_and_reports_nothing() {
        let fixture = Fixture::new();
        fixture.listening.mark_listening_for_test();

        let (control, outputs) = fixture
            .start(LONG_INTERVAL, ManualClock::at_millis(1_700_000_000_000))
            .await;
        assert_eq!(fixture.heartbeat().as_deref(), Some("1700000000"));

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test]
    async fn writes_a_heartbeat_every_interval() {
        let fixture = Fixture::new();
        let clock = ManualClock::at_millis(1_700_000_000_000);
        let (control, outputs) = fixture.start(Duration::from_millis(20), Arc::clone(&clock)).await;
        assert_eq!(fixture.heartbeat().as_deref(), Some("1700000000"));

        clock.set_millis(1_700_000_005_000);
        fixture.wait_for_heartbeat("1700000005").await;
        clock.set_millis(1_700_000_010_000);
        fixture.wait_for_heartbeat("1700000010").await;

        // A heartbeat write leaves no temporary file behind.
        let entries: Vec<_> = fs::read_dir(fixture.run_path.path())
            .expect("run path should be readable")
            .map(|entry| entry.expect("entry should be readable").file_name())
            .collect();
        assert_eq!(entries, [HEARTBEAT_FILE_NAME]);

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test]
    async fn missing_run_path_keeps_the_reporter_running_without_a_report() {
        let fixture = Fixture::new();
        fixture.listening.mark_listening_for_test();
        let missing = fixture.run_path.path().join("missing");

        let (control, outputs) = fixture
            .start_in(
                &missing,
                Duration::from_millis(20),
                ManualClock::at_millis(1_700_000_000_000),
            )
            .await;

        // Failed writes don't stop the reporter.
        sleep(Duration::from_millis(100)).await;
        assert!(!control.is_finished());
        assert!(!missing.exists());

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test]
    async fn invalid_previous_heartbeat_reports_nothing_and_is_replaced() {
        let fixture = Fixture::new();
        fixture.write_previous_heartbeat("not a timestamp");
        fixture.listening.mark_listening_for_test();

        let (control, outputs) = fixture
            .start(LONG_INTERVAL, ManualClock::at_millis(1_700_000_000_000))
            .await;
        assert_eq!(fixture.heartbeat().as_deref(), Some("1700000000"));

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[tokio::test]
    async fn previous_heartbeat_later_than_now_reports_nothing() {
        let fixture = Fixture::new();
        fixture.write_previous_heartbeat("1700000100");
        fixture.listening.mark_listening_for_test();

        let (control, outputs) = fixture
            .start(LONG_INTERVAL, ManualClock::at_millis(1_700_000_000_000))
            .await;

        assert!(shutdown_and_collect(control, outputs).await.is_empty());
    }

    #[test]
    fn heartbeat_file_reads_what_it_writes() {
        let run_path = tempfile::tempdir().expect("temp directory should be created");
        let file = HeartbeatFile::new(run_path.path().join(HEARTBEAT_FILE_NAME));

        assert_eq!(file.read().expect("a missing file is a first run"), None);
        file.write(1_700_000_000).expect("the heartbeat should be written");
        assert_eq!(file.read().expect("the heartbeat should be read"), Some(1_700_000_000));
        file.write(1_700_000_005).expect("the heartbeat should be replaced");
        assert_eq!(file.read().expect("the heartbeat should be read"), Some(1_700_000_005));
        assert!(!file.temp_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn heartbeat_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;

        let run_path = tempfile::tempdir().expect("temp directory should be created");
        let file = HeartbeatFile::new(run_path.path().join(HEARTBEAT_FILE_NAME));
        file.write(1_700_000_000).expect("the heartbeat should be written");

        let mode = fs::metadata(&file.path)
            .expect("metadata should be read")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
