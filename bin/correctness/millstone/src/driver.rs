use std::{
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime},
};

use bytesize::ByteSize;
use saluki_error::{generic_error, ErrorContext as _, GenericError};
use tracing::{info, trace, warn};

use crate::{
    capture::{self, RunFacts},
    config::Config,
    corpus::Corpus,
    target::TargetSender,
};

/// How long to wait for the target to be ready before applying the start delay.
const TARGET_READY_TIMEOUT: Duration = Duration::from_secs(60);

/// How often to check whether the start file exists.
const START_FILE_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long to wait for the start file. A test case releases its senders well within this time.
const START_FILE_TIMEOUT: Duration = Duration::from_secs(600);

/// Load driver.
///
/// This struct is the central point of the application, taking the provided configuration and generating the intended
/// payloads, as well as handling sending them to the target.
pub struct Driver {
    config: Config,
    corpus: Corpus,
    sender: TargetSender,
    traffic_capture_dir: Option<PathBuf>,
    start_file: Option<PathBuf>,
}

impl Driver {
    /// Creates a new `Driver` based on the given configuration.
    ///
    /// If `output_file` is provided, the driver will write all payloads to the given file path instead of the
    /// configured target. The configured target is still used to determine corpus generation parameters (for example,
    /// framing), so the bytes written to the file are identical to what would be sent over the wire.
    ///
    /// # Errors
    ///
    /// If an error occurs while creating the corpus, it will be returned.
    pub fn new(config: Config, output_file: Option<PathBuf>) -> Result<Self, GenericError> {
        let corpus = Corpus::from_config(&config).error_context("Failed to generate test corpus.")?;
        let sender = match output_file {
            Some(path) => TargetSender::from_file(&path).error_context("Failed to create file target sender.")?,
            None => TargetSender::from_config(&config).error_context("Failed to create target sender.")?,
        };

        Ok(Self {
            config,
            corpus,
            sender,
            traffic_capture_dir: None,
            start_file: None,
        })
    }

    /// Captures the payload stream this run sent into `dir`.
    ///
    /// The capture is written after the send loop has been timed, so requesting one cannot skew the run's reported
    /// send rate.
    pub fn with_traffic_capture_dir(mut self, dir: PathBuf) -> Self {
        self.traffic_capture_dir = Some(dir);
        self
    }

    /// Sets a file that the driver waits for before it sends.
    ///
    /// The run waits until a file exists at `path` before anything else that delays the first payload: the wait for
    /// the target, the start delay, and the alignment to an aggregation bucket. Another process creates the file when
    /// the target is ready for the payloads, such as once the target knows the sender's container.
    pub fn with_start_file(mut self, path: PathBuf) -> Self {
        self.start_file = Some(path);
        self
    }

    /// Runs the driver, sending all generated payloads to the target until the configured target volume has been reached.
    ///
    /// # Errors
    ///
    /// If an error occurs while sending payloads to the target, it will be returned.
    pub fn run(mut self) -> Result<(), GenericError> {
        let payloads = self.corpus.into_payloads();
        let mut borrowed_payloads = payloads.iter().map(|b| &b[..]).cycle();

        let mut payloads_sent = 0;
        let mut payload_bytes_sent = 0;
        let mut partial_sends = 0;

        let max_payloads = self.config.volume.get();

        if let Some(start_file) = &self.start_file {
            // panoramic's `release` operation reads this line, with the quoted path, to know that the sender waits.
            info!("Waiting for start file '{}' to exist.", start_file.display());
            wait_for_file(start_file, START_FILE_TIMEOUT)?;
            info!("Start file exists.");
        }

        if self.config.start_delay_secs > 0 {
            // The delay gives the target time to finish starting up, so it only counts from when the target is ready.
            self.sender
                .wait_until_ready(TARGET_READY_TIMEOUT)
                .error_context("Target did not become ready before the start delay.")?;
            info!(
                "Target is ready. Waiting {} seconds before sending.",
                self.config.start_delay_secs
            );
            std::thread::sleep(Duration::from_secs(self.config.start_delay_secs));
        }

        // If we're trying to align to an aggregation bucket's start, figure out how long we need to wait and then add 1
        // second to that just to ensure we don't start sending until we're within the bucket window.
        if let Some(aggregation_bucket_width_secs) = self.config.aggregation_bucket_width_secs {
            let now_secs = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let next_bucket_boundary_secs = aggregation_bucket_width_secs - (now_secs % aggregation_bucket_width_secs);

            info!(
                "Waiting for next aggregation bucket boundary in {} seconds.",
                next_bucket_boundary_secs
            );

            std::thread::sleep(Duration::from_secs(next_bucket_boundary_secs + 1));
        }

        let start = Instant::now();

        let send_delay = (self.config.send_delay_us > 0).then(|| Duration::from_micros(self.config.send_delay_us));

        // A send failure breaks the loop instead of returning immediately, so the prefix that did make it onto the
        // wire is still captured below before the error is reported.
        let mut send_error = None;

        loop {
            if payloads_sent >= max_payloads {
                break;
            }

            let payload = borrowed_payloads.next().unwrap();
            let bytes_sent = match self.sender.send(payload) {
                Ok(bytes_sent) => bytes_sent,
                Err(e) => {
                    send_error = Some(e);
                    break;
                }
            };

            trace!(payload_len = payload.len(), bytes_sent, "Payload sent.");

            if let Some(delay) = send_delay {
                thread::sleep(delay);
            }

            payload_bytes_sent += bytes_sent as u64;
            payloads_sent += 1;
            if payload.len() != bytes_sent {
                partial_sends += 1;
            }
        }

        let send_duration = start.elapsed();

        if send_error.is_none() {
            let throughput_bps = ByteSize((payload_bytes_sent as f64 / send_duration.as_secs_f64()) as u64);
            let payload_bytes_sent_human = ByteSize(payload_bytes_sent);
            let pct_partial_sends = (partial_sends as f64 / payloads_sent as f64) * 100.0;
            info!(
                "Sent {} payloads ({}), with {} partial sends ({}% of total), over {:?} ({}/s).",
                payloads_sent,
                payload_bytes_sent_human.display().si(),
                partial_sends,
                pct_partial_sends,
                send_duration,
                throughput_bps.display().si()
            );
        }

        // Written after the run is measured, so the capture stays out of the reported send timing. Written on a send
        // error too: the payloads already sent are exactly the input this diagnostic exists to preserve.
        if let Some(dir) = self.traffic_capture_dir.as_deref() {
            let facts = RunFacts {
                seed: self.config.seed.iter().map(|b| format!("{:02x}", b)).collect(),
                payload_kind: self.config.corpus.payload.name(),
                target_kind: self.config.target_kind(),
                send_delay_us: self.config.send_delay_us,
                reconnect_after_payloads: self.config.reconnect_after_payloads.map(std::num::NonZeroUsize::get),
                volume: max_payloads,
                payloads_sent,
                wire_bytes: payload_bytes_sent,
                partial_sends,
                complete: send_error.is_none(),
            };

            // A lost capture is a lost diagnostic, not a failed run.
            if let Err(e) = capture::write_input_capture(dir, &payloads, facts) {
                warn!(error = %e, "Failed to write input traffic capture.");
            }
        }

        match send_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// Blocks until a file exists at `path`, for at most `timeout`.
///
/// # Errors
///
/// If the file does not exist within `timeout`, or its existence cannot be checked, an error is returned.
fn wait_for_file(path: &Path, timeout: Duration) -> Result<(), GenericError> {
    let deadline = Instant::now() + timeout;
    loop {
        let exists = path
            .try_exists()
            .with_error_context(|| format!("Failed to check whether start file '{}' exists.", path.display()))?;
        if exists {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(generic_error!(
                "Start file '{}' did not appear within {:?}.",
                path.display(),
                timeout
            ));
        }
        thread::sleep(START_FILE_POLL_INTERVAL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_until_the_start_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("start");
        // Taken before the creator starts, so the wait cannot seem shorter than the creator's sleep.
        let started = Instant::now();
        let creator = {
            let path = path.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                std::fs::File::create(&path).unwrap();
            })
        };
        wait_for_file(&path, Duration::from_secs(30)).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert!(path.exists());
        creator.join().unwrap();
    }

    #[test]
    fn a_start_file_that_does_not_appear_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = wait_for_file(&dir.path().join("start"), Duration::from_millis(200)).unwrap_err();
        assert!(error.to_string().contains("did not appear within"), "{}", error);
    }
}
