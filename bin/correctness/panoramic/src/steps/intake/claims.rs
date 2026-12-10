//! The sets of items that the claims of the intake steps name.
//!
//! An intake step builds the items of each claim it makes here, so that no two steps spell a kind differently. A
//! metric is named by its name, and a span, a group of trace statistics and a log by its service.

use super::points::Points;
use crate::core::claim::{Items, Names};

pub(crate) const SPANS: &str = "spans";
pub(crate) const TRACE_STATS: &str = "trace_stats";
pub(crate) const LOGS: &str = "logs";

const METRICS: &str = "metrics";

/// The metrics whose name starts with `prefix`. With `points`, only their points of that class.
pub(crate) fn metrics(prefix: &str, points: Option<Points>) -> Items {
    Items {
        kind: METRICS,
        name: Names::Prefix(prefix.to_string()),
        class: points.map(Points::class_path).unwrap_or_default().to_vec(),
    }
}

/// The items of `kind`, one of [`SPANS`], [`TRACE_STATS`] and [`LOGS`], of the service `service`.
pub(crate) fn of_service(kind: &'static str, service: &str) -> Items {
    Items {
        kind,
        name: Names::Exact(service.to_string()),
        class: Vec::new(),
    }
}
