//! Keeps the warnings that loading the local configuration emits until logging is initialized.
//!
//! ADP loads its local configuration before it initializes logging, because the logging settings are
//! part of that configuration. A warning that translation emits at that time has no subscriber to
//! receive it. [`capture`] runs a closure with a subscriber that keeps each warning and error, and
//! [`DeferredWarning::log`] emits a kept event again once logging is initialized.

use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::{error, warn, Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

/// A warning or error event that was emitted before logging was initialized.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DeferredWarning {
    level: Level,
    message: String,
}

impl DeferredWarning {
    /// Emits the event again, at its original level.
    pub(crate) fn log(&self) {
        if self.level == Level::ERROR {
            error!("{}", self.message);
        } else {
            warn!("{}", self.message);
        }
    }

    /// Returns the event's message, followed by each of its other fields as `name=value`.
    #[cfg(test)]
    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

#[derive(Clone, Default)]
struct CaptureLayer(Arc<Mutex<Vec<DeferredWarning>>>);

impl<S: Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        // A less verbose level compares as lower: this keeps `WARN` and `ERROR`.
        let level = *event.metadata().level();
        if level > Level::WARN {
            return;
        }

        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut message = fields.message;
        for (name, value) in fields.others {
            let _ = write!(message, " {name}={value}");
        }
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(DeferredWarning { level, message });
    }
}

#[derive(Default)]
struct Fields {
    message: String,
    others: Vec<(&'static str, String)>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.record(field, value.to_string());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.record(field, format!("{value:?}"));
    }
}

impl Fields {
    fn record(&mut self, field: &Field, value: String) {
        if field.name() == "message" {
            self.message = value;
        } else {
            self.others.push((field.name(), value));
        }
    }
}

/// Runs `f` and returns its result together with each warning and error event it emitted.
///
/// The events go only to the returned list, not to any subscriber already set.
pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<DeferredWarning>) {
    let layer = CaptureLayer::default();
    let subscriber = tracing_subscriber::registry().with(layer.clone());
    let result = tracing::subscriber::with_default(subscriber, f);
    let warnings = std::mem::take(&mut *layer.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    (result, warnings)
}

#[cfg(test)]
mod tests {
    use tracing::{info, Level};

    use super::*;
    use crate::compatibility::log_capture;

    #[test]
    fn capture_keeps_warnings_and_errors_with_their_fields() {
        let ((), warnings) = capture(|| {
            info!("not kept");
            warn!(config_key = "some_key", "Kept warning.");
            error!("Kept error.");
        });

        assert_eq!(
            warnings,
            vec![
                DeferredWarning {
                    level: Level::WARN,
                    message: "Kept warning. config_key=some_key".to_string(),
                },
                DeferredWarning {
                    level: Level::ERROR,
                    message: "Kept error.".to_string(),
                },
            ]
        );
    }

    #[test]
    fn log_emits_the_event_again_at_its_level() {
        let ((), warnings) = capture(|| {
            warn!("A warning.");
            error!("An error.");
        });

        let ((), events) = log_capture::capture(|| warnings.iter().for_each(DeferredWarning::log));

        let logged: Vec<_> = events
            .iter()
            .map(|event| (event.level, event.fields["message"].as_str()))
            .collect();
        assert_eq!(logged, [(Level::WARN, "A warning."), (Level::ERROR, "An error.")]);
    }
}
