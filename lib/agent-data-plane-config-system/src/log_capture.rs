//! Captures the tracing events that a test emits, with each event's target, level, and fields.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::subscriber::DefaultGuard;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

/// One captured event. Each field value is its `Display` form, or its `Debug` form when the field
/// has no `Display` form.
#[derive(Clone)]
pub(crate) struct CapturedEvent {
    pub(crate) target: String,
    pub(crate) level: Level,
    pub(crate) fields: HashMap<String, String>,
}

impl CapturedEvent {
    /// Returns the event's message, which is empty when the event has none.
    pub(crate) fn message(&self) -> &str {
        self.fields.get("message").map_or("", String::as_str)
    }

    /// Returns the target, the level, and every field of the event as one string, to search for text.
    pub(crate) fn rendered(&self) -> String {
        let mut fields: Vec<_> = self
            .fields
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        fields.sort();
        format!("{} {} {}", self.level, self.target, fields.join(" "))
    }
}

#[derive(Clone, Default)]
struct CaptureLayer(Arc<Mutex<Vec<CapturedEvent>>>);

impl<S: Subscriber> Layer<S> for CaptureLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = FieldValues::default();
        event.record(&mut fields);
        self.0.lock().unwrap().push(CapturedEvent {
            target: event.metadata().target().to_string(),
            level: *event.metadata().level(),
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

/// Events that the current thread emits while this value lives.
///
/// Use it where the code under test awaits: a `current_thread` test runtime runs every task on the test's thread.
pub(crate) struct Capture {
    layer: CaptureLayer,
    _guard: DefaultGuard,
}

impl Capture {
    /// Starts capturing the events that the current thread emits.
    pub(crate) fn start() -> Self {
        let layer = CaptureLayer::default();
        let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer.clone()));
        Self { layer, _guard: guard }
    }

    /// Returns the events captured since the last call.
    pub(crate) fn take(&self) -> Vec<CapturedEvent> {
        std::mem::take(&mut *self.layer.0.lock().unwrap())
    }
}

/// Runs `f` with a subscriber that captures every event, and returns `f`'s result and the events.
pub(crate) fn capture<T>(f: impl FnOnce() -> T) -> (T, Vec<CapturedEvent>) {
    let capture = Capture::start();
    let result = f();
    (result, capture.take())
}
