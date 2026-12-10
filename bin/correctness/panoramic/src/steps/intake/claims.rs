//! The sets of items that the claims of the intake steps name.
//!
//! An intake step builds the items of each claim it makes here, so that no two steps spell a kind differently. A
//! metric is named by its name, and a span, a group of trace statistics and a log by its service.

use super::points::Points;
use crate::core::claim::{Items, Names};

/// A kind of item that an intake holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Metrics,
    Spans,
    TraceStats,
    Logs,
}

impl Kind {
    /// The name of the kind, as a claim shows it.
    fn name(self) -> &'static str {
        match self {
            Self::Metrics => "metrics",
            Self::Spans => "spans",
            Self::TraceStats => "trace_stats",
            Self::Logs => "logs",
        }
    }

    /// What the names of items of this kind name, or `None` if they are the names of the items.
    fn named_by(self) -> Option<&'static str> {
        match self {
            Self::Metrics => None,
            Self::Spans | Self::TraceStats | Self::Logs => Some("service"),
        }
    }

    /// The items of this kind with the names `name` and the class `class`.
    fn items(self, name: Names, class: &'static [&'static str]) -> Items {
        Items {
            kind: self.name(),
            named_by: self.named_by(),
            name,
            class,
        }
    }
}

/// The metrics whose name starts with `prefix`. With `points`, only their points of that class.
pub(crate) fn metrics(prefix: &str, points: Option<Points>) -> Items {
    Kind::Metrics.items(
        Names::Prefix(prefix.to_string()),
        points.map(Points::class_path).unwrap_or_default(),
    )
}

/// The spans of the service `service`.
pub(crate) fn spans(service: &str) -> Items {
    Kind::Spans.items(Names::Exact(service.to_string()), &[])
}

/// The groups of trace statistics of the service `service`.
pub(crate) fn trace_stats(service: &str) -> Items {
    Kind::TraceStats.items(Names::Exact(service.to_string()), &[])
}

/// The logs of the service `service`.
pub(crate) fn logs(service: &str) -> Items {
    Kind::Logs.items(Names::Exact(service.to_string()), &[])
}
