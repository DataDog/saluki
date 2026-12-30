//! Keeps the warnings that loading the local configuration emits until logging is initialized.
//!
//! ADP loads its local configuration before it initializes logging, because the logging settings are
//! part of that configuration. A warning that the load emits at that time has no subscriber to
//! receive it. [`capture`] runs a closure with a subscriber that keeps each warning and error, and
//! [`DeferredWarning::log`] emits a kept event again once logging is initialized.
//!
//! The emitted event reuses the original event's metadata, so its target, level, module path, file,
//! and line are unchanged, and it carries the original fields with their original types. A log filter
//! or a reader of the log sees the same event as when the warning is emitted after logging starts.

use std::fmt;
use std::sync::{Arc, Mutex};

use tracing::field::{display, DisplayValue, Field, Value, Visit};
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

/// The most fields that an emitted event carries. The `tracing` macros accept at most 32 fields.
const MAX_FIELDS: usize = 32;

/// A warning or error event that was emitted before logging was initialized.
#[derive(Clone, Debug)]
pub(crate) struct DeferredWarning {
    metadata: &'static Metadata<'static>,
    fields: Vec<(Field, Recorded)>,
}

/// A field value as the event recorded it.
#[derive(Clone, Debug)]
enum Recorded {
    Bool(bool),
    I64(i64),
    U64(u64),
    F64(f64),
    Str(String),
    /// A value recorded through its `Debug` form, such as a message or a `%` or `?` field. It is
    /// emitted again as that text, through `Debug`, so that it is formatted as before.
    Formatted(DisplayValue<String>),
}

impl Recorded {
    fn as_value(&self) -> &dyn Value {
        match self {
            Self::Bool(value) => value,
            Self::I64(value) => value,
            Self::U64(value) => value,
            Self::F64(value) => value,
            Self::Str(value) => value,
            Self::Formatted(value) => value,
        }
    }
}

impl DeferredWarning {
    /// Emits the event again, with its original metadata and fields, to the current subscriber.
    pub(crate) fn log(&self) {
        let fields = self.metadata.fields();
        match self.fields.first() {
            // An event with no fields records an empty value set.
            None => self.dispatch(&fields.value_set(&[])),
            Some((first, _)) => {
                // A value set takes a fixed-size array. Slots past the recorded fields repeat the
                // first field without a value, which a subscriber doesn't see.
                let mut values: [(&Field, Option<&dyn Value>); MAX_FIELDS] = [(first, None); MAX_FIELDS];
                for (slot, (field, value)) in values.iter_mut().zip(&self.fields) {
                    *slot = (field, Some(value.as_value()));
                }
                self.dispatch(&fields.value_set(&values));
            }
        }
    }

    fn dispatch(&self, values: &tracing::field::ValueSet<'_>) {
        // As the `tracing` macros do, ask the subscriber whether it wants the event before sending it.
        tracing::dispatcher::get_default(|dispatch| {
            if dispatch.enabled(self.metadata) {
                dispatch.event(&Event::new(self.metadata, values));
            }
        });
    }

    /// Returns the event's message, followed by each of its other fields as `name=value`.
    #[cfg(test)]
    pub(crate) fn message(&self) -> String {
        let text = |value: &Recorded| match value {
            Recorded::Bool(value) => value.to_string(),
            Recorded::I64(value) => value.to_string(),
            Recorded::U64(value) => value.to_string(),
            Recorded::F64(value) => value.to_string(),
            Recorded::Str(value) => value.clone(),
            Recorded::Formatted(value) => format!("{value:?}"),
        };
        let mut message = String::new();
        let mut others = String::new();
        for (field, value) in &self.fields {
            if field.name() == "message" {
                message = text(value);
            } else {
                others.push_str(&format!(" {}={}", field.name(), text(value)));
            }
        }
        message + &others
    }
}

#[derive(Clone, Default)]
struct CaptureLayer(Arc<Mutex<Vec<DeferredWarning>>>);

impl<S: Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        // A less verbose level compares as lower: this keeps `WARN` and `ERROR`.
        if *event.metadata().level() > Level::WARN {
            return;
        }

        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(DeferredWarning {
                metadata: event.metadata(),
                fields: fields.0,
            });
    }
}

#[derive(Default)]
struct Fields(Vec<(Field, Recorded)>);

impl Fields {
    fn push(&mut self, field: &Field, value: Recorded) {
        if self.0.len() < MAX_FIELDS {
            self.0.push((field.clone(), value));
        }
    }
}

impl Visit for Fields {
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push(field, Recorded::Bool(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push(field, Recorded::I64(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push(field, Recorded::U64(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.push(field, Recorded::F64(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field, Recorded::Str(value.to_string()));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.push(field, Recorded::Formatted(display(format!("{value:?}"))));
    }
}

/// Runs `f` and returns its result together with each warning and error event it emitted.
///
/// The events go only to the returned list, not to any subscriber already set.
pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<DeferredWarning>) {
    let layer = CaptureLayer::default();
    let subscriber = tracing_subscriber::registry().with(layer.clone());
    let result = tracing::subscriber::with_default(subscriber, f);
    // `tracing` caches which events are enabled when a subscriber registers, but not when one drops. Without this, the
    // process keeps the capturing subscriber's level, and each disabled `debug!` and `trace!` asks the log filter.
    tracing::callsite::rebuild_interest_cache();
    let warnings = std::mem::take(&mut *layer.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    (result, warnings)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tracing::level_filters::LevelFilter;
    use tracing::{error, info, warn, Level};

    use super::*;
    use crate::compatibility::log_capture;

    #[test]
    fn capture_keeps_warnings_and_errors_with_their_fields() {
        let ((), warnings) = capture(|| {
            info!("not kept");
            warn!(config_key = "some_key", "Kept warning.");
            error!("Kept error.");
        });

        let kept: Vec<_> = warnings
            .iter()
            .map(|warning| (*warning.metadata.level(), warning.message()))
            .collect();
        assert_eq!(
            kept,
            [
                (Level::WARN, "Kept warning. config_key=some_key".to_string()),
                (Level::ERROR, "Kept error.".to_string()),
            ]
        );
    }

    #[test]
    fn log_emits_the_same_event_again() {
        let error = std::io::Error::other("broken");
        let ((), warnings) = capture(|| {
            warn!(config_key = "some_key", count = 3, enabled = true, %error, "A warning.");
            error!("An error.");
        });

        let ((), events) = log_capture::capture(|| warnings.iter().for_each(DeferredWarning::log));

        assert_eq!(events.len(), 2);
        let warning = &events[0];
        assert_eq!(warning.level, Level::WARN);
        assert_eq!(warning.target, module_path!());
        assert_eq!(warning.fields["message"], "A warning.");
        assert_eq!(warning.fields["config_key"], "some_key");
        assert_eq!(warning.fields["count"], "3");
        assert_eq!(warning.fields["enabled"], "true");
        assert_eq!(warning.fields["error"], "broken");
        assert_eq!(warning.fields.len(), 5);
        assert_eq!(events[1].level, Level::ERROR);
        assert_eq!(events[1].target, module_path!());
        assert_eq!(events[1].fields["message"], "An error.");
    }

    #[test]
    fn log_keeps_the_type_of_each_field() {
        #[derive(Default)]
        struct Kinds(Vec<String>);

        impl Visit for Kinds {
            fn record_bool(&mut self, field: &Field, _: bool) {
                self.0.push(format!("{}: bool", field.name()));
            }
            fn record_i64(&mut self, field: &Field, _: i64) {
                self.0.push(format!("{}: i64", field.name()));
            }
            fn record_str(&mut self, field: &Field, _: &str) {
                self.0.push(format!("{}: str", field.name()));
            }
            fn record_debug(&mut self, field: &Field, _: &dyn fmt::Debug) {
                self.0.push(format!("{}: debug", field.name()));
            }
        }

        let ((), warnings) = capture(|| warn!(config_key = "some_key", count = -3, enabled = true, "A warning."));
        let ((), rewarned) = capture(|| warnings[0].log());
        assert_eq!(rewarned.len(), 1);

        let mut kinds = Kinds::default();
        for (field, value) in &rewarned[0].fields {
            value.as_value().record(field, &mut kinds);
        }
        kinds.0.sort();
        assert_eq!(
            kinds.0,
            ["config_key: str", "count: i64", "enabled: bool", "message: debug"]
        );
    }

    #[test]
    fn capture_does_not_leave_every_log_level_enabled() {
        // Regression: a capture left the process-wide level at `TRACE`, so each disabled `debug!` and `trace!` on a hot
        // path asked the log filter. Another test's subscriber can raise the level too, so try until it is gone.
        let subscriber = tracing_subscriber::registry().with(LevelFilter::WARN);
        tracing::subscriber::with_default(subscriber, || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                capture(|| ());
                if LevelFilter::current() == LevelFilter::WARN {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "the level stays at {}",
                    LevelFilter::current()
                );
                std::thread::yield_now();
            }
        });
    }
}
