//! Retry state of a logs destination.
//!
//! The error count belongs to the destination, not to a payload: a request that fails waits for the backoff of the
//! error count of its destination, so failures in any request lengthen the backoff of all of them, and a request that
//! succeeds shortens it again.
//!
//! The backoff is saluki-io's `ExponentialBackoff`, as in the shared forwarder. It differs from the Agent's
//! `ExpBackoffPolicy` (`pkg/util/backoff`): the error count has no cap, and the jitter applies before the clamp to the
//! maximum. The Agent also waits before every attempt of a destination with errors, where this destination waits only
//! after a failure. Issue #4111 tracks these differences.

use std::{sync::Mutex, time::Duration};

use saluki_io::net::util::retry::ExponentialBackoff;
use tokio::sync::watch;

/// Backoff settings of a logs destination.
///
/// The configuration layer replaces invalid values with the Agent's defaults: `base` and `max` must be positive, and
/// `factor` must be `2` or more. A `max` below `base` reads as `base`.
#[derive(Clone, Debug, PartialEq)]
pub struct LogsBackoffConfiguration {
    /// Base of the exponential backoff.
    ///
    /// Defaults to 1 second.
    pub base: Duration,

    /// Jitter factor: a backoff is between the computed backoff divided by this factor and the computed backoff.
    ///
    /// Defaults to `2`.
    pub factor: f64,

    /// Longest backoff.
    ///
    /// Defaults to 120 seconds.
    pub max: Duration,

    /// Number of errors that a request that doesn't need a retry removes from the error count.
    ///
    /// Defaults to `2`.
    pub recovery_interval: u32,

    /// Whether a request that doesn't need a retry resets the error count.
    ///
    /// Defaults to `false`.
    pub recovery_reset: bool,
}

impl Default for LogsBackoffConfiguration {
    /// Returns the Agent's default logs sender backoff.
    fn default() -> Self {
        Self {
            base: Duration::from_secs(1),
            factor: 2.0,
            max: Duration::from_secs(120),
            recovery_interval: 2,
            recovery_reset: false,
        }
    }
}

/// Retry state that all the requests of one destination share.
pub(super) struct RetryState {
    /// Backoff of the destination.
    backoff: ExponentialBackoff,

    /// Number of errors that a request that doesn't need a retry removes from the error count. `None` resets the count.
    recovery_interval: Option<u32>,

    /// Number of errors that the backoff counts.
    errors: Mutex<u32>,

    /// Whether the destination is retrying: whether its latest request outcome was an error worth a retry.
    is_retrying: watch::Sender<bool>,
}

impl RetryState {
    /// Creates the retry state of a destination that has no errors yet.
    pub(super) fn new(config: &LogsBackoffConfiguration) -> Self {
        // `ExponentialBackoff` needs a maximum at or above its minimum.
        let max = config.max.max(config.base);
        let (is_retrying, _) = watch::channel(false);
        Self {
            backoff: ExponentialBackoff::with_jitter(config.base, max, config.factor),
            recovery_interval: (!config.recovery_reset).then_some(config.recovery_interval),
            errors: Mutex::new(0),
            is_retrying,
        }
    }

    /// Returns a receiver that reports whether the destination is retrying.
    pub(super) fn subscribe(&self) -> watch::Receiver<bool> {
        self.is_retrying.subscribe()
    }

    /// Records an error that the request retries, and reports that the destination is retrying.
    ///
    /// Returns the new error count, and the time that the request waits before its next attempt.
    pub(super) fn record_retryable_error(&self) -> (u32, Duration) {
        // Report the state under the lock, so that the reports follow the order of the error count updates.
        let errors = {
            let mut errors = self.errors.lock().unwrap();
            *errors = errors.saturating_add(1);
            self.set_retrying(true);
            *errors
        };
        (errors, self.backoff.clone().get_backoff_duration(errors))
    }

    /// Records a request that doesn't need a retry, because it succeeded or because the intake rejected it for good.
    pub(super) fn record_completion(&self) {
        let mut errors = self.errors.lock().unwrap();
        *errors = match self.recovery_interval {
            Some(interval) => errors.saturating_sub(interval),
            None => 0,
        };
        self.set_retrying(false);
    }

    /// Reports that the destination is no longer retrying, without changing the error count.
    pub(super) fn clear_retrying(&self) {
        self.set_retrying(false);
    }

    fn set_retrying(&self, retrying: bool) {
        self.is_retrying.send_if_modified(|current| {
            let changed = *current != retrying;
            *current = retrying;
            changed
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A backoff without jitter, so that each error count gives one wait.
    fn without_jitter() -> LogsBackoffConfiguration {
        LogsBackoffConfiguration {
            factor: 1.0,
            ..LogsBackoffConfiguration::default()
        }
    }

    #[test]
    fn the_backoff_doubles_with_each_error_up_to_its_maximum() {
        let state = RetryState::new(&without_jitter());
        for expected_secs in [2, 4, 8, 16, 32, 64, 120, 120] {
            let (_, backoff) = state.record_retryable_error();
            assert_eq!(Duration::from_secs(expected_secs), backoff);
        }
    }

    #[test]
    fn a_completion_removes_the_recovery_interval_from_the_error_count() {
        let state = RetryState::new(&without_jitter());
        for _ in 0..3 {
            state.record_retryable_error();
        }

        // Three errors, minus two, plus the new one: the backoff of two errors.
        state.record_completion();
        assert_eq!((2, Duration::from_secs(4)), state.record_retryable_error());
    }

    #[test]
    fn recovery_reset_clears_every_error() {
        let state = RetryState::new(&LogsBackoffConfiguration {
            recovery_reset: true,
            ..without_jitter()
        });
        for _ in 0..5 {
            state.record_retryable_error();
        }

        state.record_completion();
        assert_eq!((1, Duration::from_secs(2)), state.record_retryable_error());
    }

    #[test]
    fn a_maximum_below_the_base_reads_as_the_base() {
        let state = RetryState::new(&LogsBackoffConfiguration {
            base: Duration::from_secs(10),
            max: Duration::from_secs(1),
            ..without_jitter()
        });

        assert_eq!((1, Duration::from_secs(10)), state.record_retryable_error());
    }

    #[test]
    fn the_retry_state_reports_retrying_transitions() {
        let state = RetryState::new(&without_jitter());
        let mut is_retrying = state.subscribe();
        assert!(!*is_retrying.borrow_and_update());

        state.record_retryable_error();
        assert!(is_retrying.has_changed().unwrap());
        assert!(*is_retrying.borrow_and_update());
        state.record_retryable_error();
        assert!(!is_retrying.has_changed().unwrap(), "already retrying");

        state.record_completion();
        assert!(!*is_retrying.borrow_and_update());
    }
}
