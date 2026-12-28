//! Shared test-support helpers for `saluki-core`'s own unit and integration tests.
//!
//! This module is `#[cfg(test)]`-only and exists so that the runtime (supervision) and topology tests can share a
//! single readiness-polling barrier instead of hand-rolling bespoke poll loops or reaching for blind, fixed-duration
//! `sleep`s as startup/shutdown barriers. It also holds [`log_capture`], which tests use to assert on the tracing events
//! that the crate emits.

use std::time::Duration;

/// Default overall time budget before [`wait_until`] gives up and panics.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Interval between successive evaluations of the condition.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Polls `condition` until it returns `true`, or panics once the default deadline elapses.
///
/// This is the canonical readiness barrier for the crate's async tests. Prefer it over a blind `sleep` when a test
/// needs to wait for a startup or shutdown condition (a supervisor becoming running, a worker recording that it
/// started, a child count draining to zero, and so on): it re-checks the condition every few milliseconds and returns
/// as soon as it holds, which is both faster and far less flaky than sleeping for a fixed duration and hoping the work
/// finished.
///
/// `description` is folded into the panic message so a timeout points precisely at what never became true.
///
/// # Panics
///
/// Panics if `condition` does not return `true` within the default timeout ([`DEFAULT_TIMEOUT`]).
pub(crate) async fn wait_until(description: &str, condition: impl FnMut() -> bool) {
    wait_until_within(DEFAULT_TIMEOUT, description, condition).await;
}

/// Like [`wait_until`], but with a caller-specified overall time budget.
///
/// # Panics
///
/// Panics if `condition` does not return `true` within `timeout`.
pub(crate) async fn wait_until_within(timeout: Duration, description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }

        if tokio::time::Instant::now() >= deadline {
            panic!("timed out after {timeout:?} waiting until {description}");
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Captures the tracing events emitted on the current thread, with each event's target, level,
/// message, and fields.
pub(crate) mod log_capture {
    use std::collections::HashMap;
    use std::fmt;
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::subscriber::DefaultGuard;
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

    /// One captured event. Each field value is its `Display` form, or its `Debug` form when the
    /// field has no `Display` form. The `message` field is in `message`, not in `fields`.
    pub(crate) struct CapturedEvent {
        pub(crate) target: String,
        pub(crate) level: Level,
        pub(crate) message: String,
        pub(crate) fields: HashMap<String, String>,
    }

    #[derive(Clone, Default)]
    pub(crate) struct CapturedLogs(Arc<Mutex<Vec<CapturedEvent>>>);

    impl CapturedLogs {
        /// Removes and returns the events captured so far.
        pub(crate) fn events(&self) -> Vec<CapturedEvent> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }
    }

    impl<S: Subscriber> Layer<S> for CapturedLogs {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut fields = FieldValues::default();
            event.record(&mut fields);
            let message = fields.0.remove("message").unwrap_or_default();
            self.0.lock().unwrap().push(CapturedEvent {
                target: event.metadata().target().to_string(),
                level: *event.metadata().level(),
                message,
                fields: fields.0,
            });
        }
    }

    #[derive(Default)]
    struct FieldValues(HashMap<String, String>);

    impl Visit for FieldValues {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_string(), value.to_string());
        }

        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.0.insert(field.name().to_string(), format!("{value:?}"));
        }
    }

    /// Captures events on the current thread until the returned guard is dropped. A
    /// current-thread Tokio runtime runs its tasks on this thread, so their events are captured
    /// too.
    pub(crate) fn set_default() -> (CapturedLogs, DefaultGuard) {
        let logs = CapturedLogs::default();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(logs.clone()));
        (logs, guard)
    }
}
